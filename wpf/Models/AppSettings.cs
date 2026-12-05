using System;
using System.Collections.Generic;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;

namespace WifiPriority.Models
{
    /// <summary>校园网自动认证配置（与 Tauri 版 CampusAuthConfig 字段名完全一致，PascalCase）。</summary>
    public class CampusAuthConfig
    {
        public bool Enabled { get; set; } = false;
        public string Ssid { get; set; } = "";
        public string Mode { get; set; } = "WebView";           // "WebView" | "Http"
        public string PortalUrl { get; set; } = "";
        public string Username { get; set; } = "";
        public string Password { get; set; } = "";              // 落盘时经 DPAPI 加密为 "dpapi:<base64>"
        public string Isp { get; set; } = "";
        public int RetryIntervalSec { get; set; } = 15;
        public string UserSelector { get; set; } = "";
        public string PassSelector { get; set; } = "";
        public string SubmitSelector { get; set; } = "";
        public string HttpUrl { get; set; } = "";
        public string HttpMethod { get; set; } = "POST";        // "POST" | "GET"
        public string HttpContentType { get; set; } = "application/x-www-form-urlencoded";
        public string HttpHeaders { get; set; } = "";
        public string HttpBody { get; set; } = "";
        public string HttpSuccessKeyword { get; set; } = "";

        public void Sanitize()
        {
            Ssid = (Ssid ?? "").Trim();
            PortalUrl = (PortalUrl ?? "").Trim();
            Username = (Username ?? "").Trim();
            Password = Password ?? "";
            Isp = (Isp ?? "").Trim();
            if (RetryIntervalSec < 5) RetryIntervalSec = 5;
            if (RetryIntervalSec > 300) RetryIntervalSec = 300;
            if (Mode != "WebView" && Mode != "Http") Mode = "WebView";
            HttpMethod = string.Equals((HttpMethod ?? "").Trim(), "GET", StringComparison.OrdinalIgnoreCase) ? "GET" : "POST";
            if (string.IsNullOrWhiteSpace(HttpContentType)) HttpContentType = "application/x-www-form-urlencoded";
            UserSelector = UserSelector ?? "";
            PassSelector = PassSelector ?? "";
            SubmitSelector = SubmitSelector ?? "";
            HttpUrl = (HttpUrl ?? "").Trim();
            HttpHeaders = HttpHeaders ?? "";
            HttpBody = HttpBody ?? "";
            HttpSuccessKeyword = HttpSuccessKeyword ?? "";
        }

        public bool MatchesSsid(string ssid) =>
            Enabled && !string.IsNullOrEmpty(Ssid) && !string.IsNullOrEmpty(ssid)
            && string.Equals(Ssid, ssid.Trim(), StringComparison.OrdinalIgnoreCase);

        public CampusAuthConfig Clone() => (CampusAuthConfig)MemberwiseClone();
    }

    public class CampusAuthStatus
    {
        public string State { get; set; } = "idle"; // idle / authenticating / capturing / ok / failed
        public string Message { get; set; } = "尚未触发认证";
        public long LastAt { get; set; } = 0;
        public int RetryCount { get; set; } = 0;
    }

    public class AppSettings
    {
        // 优先级列表（越靠前优先级越高，保存的是 WiFi 名称 SSID，要求与系统配置文件名一致）
        public List<string> Priorities { get; set; } = new List<string>();

        // 切换策略
        public int ScanIntervalSec { get; set; } = 3;     // 主动扫描间隔（秒），0 = 连续扫描（最快）
        public int UpThreshold { get; set; } = 60;        // 目标网络信号 >= 此值才会切过去（百分比）
        public int DownThreshold { get; set; } = 40;      // 当前网络信号 < 此值视为过弱/丢失
        public int ConfirmMs { get; set; } = 400;         // 候选网络持续保持最优多少毫秒才切换（0 = 立即）
        public int CooldownSec { get; set; } = 8;         // 两次“升级”切换之间的最短间隔
        public int ManualPauseMinutes { get; set; } = 10; // 检测到手动切换后暂停自动切换的分钟数，0 = 不暂停
        public bool TakeoverUnlisted { get; set; } = true; // 当前连接的网络不在列表中时，是否也切到列表中的网络
        public bool InternetCheck { get; set; } = true;    // 联网检测：链路/网关/公网不可用时视为不可用（v1.1.8 起默认开启）
        // v1.1.8 链路健康检测（硬件读数 + 网关 + 公网分层检测）；字段名与 Tauri 版一致，两版共用 settings.json
        public int StallMs { get; set; } = 1000;           // 距最后一次收到数据多久算“怀疑”（墙钟）
        public int HeartbeatMs { get; set; } = 1500;       // 完全空闲时，多久没收到任何数据就去 ping 一次网关
        public int WanIntervalSec { get; set; } = 4;       // 健康时公网探测间隔
        public int WanTimeoutMs { get; set; } = 900;       // 单次公网探测超时
        public int IpWaitMs { get; set; } = 8000;          // 刚连上后等 DHCP/网关的上限
        public int DiscGraceMs { get; set; } = 80;        // 断开后的让路窗口（信号弱 / 扫描证明原网络已消失时自动为 0）
        // v1.1.9
        public int HuntScanMs { get; set; } = 1000;        // 有更高优先级网络“还没出现”时的扫描间隔（毫秒；热点一开就能连上）；0 = 不加速，沿用 ScanIntervalSec
        public bool OverlayShowTraffic { get; set; } = true;   // 悬浮框显示实时流量与用量
        public bool Notify { get; set; } = true;           // 切换时弹出托盘通知

        // 频段偏好
        // BandPolicy: Off = 不区分频段；Same = 仅同一网络内优先偏好频段；Global = 全局偏好频段的网络优先
        public string BandPolicy { get; set; } = "Same";
        public string PreferBand { get; set; } = "5G";     // 5G（6G > 5G > 2.4G）或 2.4G

        // 外观
        public string Theme { get; set; } = "System";      // System / Light / Dark

        // 配置版本：用来在升级后把旧的“慢速”默认值迁移成新的快速默认值
        public int SchemaVersion { get; set; } = 0;

        // 桌面悬浮框
        public bool OverlayEnabled { get; set; } = true;
        public bool OverlayLocked { get; set; } = false;   // 锁定 = 不可拖动 + 鼠标穿透
        public bool OverlayShowSignal { get; set; } = true;
        public double OverlayOpacity { get; set; } = 0.95;
        public double OverlayScale { get; set; } = 1.0;
        public string OverlayAnchor { get; set; } = "TopRight"; // TopLeft/TopRight/BottomLeft/BottomRight/Free
        public double OverlayX { get; set; } = 0;
        public double OverlayY { get; set; } = 0;
        public int MinConnectSignal { get; set; } = 50;   // 连接任何“新网络”所需的最低信号（%）；低于它不会去连
        public bool StaleFilter { get; set; } = true;     // 忽略 Windows 缓存里已经消失的网络（关掉的热点）
        public string OverlayLayer { get; set; } = "Top";  // Top = 悬浮在所有窗口之上；Desktop = 只在桌面

        // v1.3.0 校园网自动认证
        public CampusAuthConfig CampusAuth { get; set; } = new CampusAuthConfig();
    }

    /// <summary>Windows DPAPI 加密辅助（与 Tauri 版 util.rs 的 CryptProtectData 互通，避免密码明文落盘）。</summary>
    public static class DpapiHelper
    {
        const string Prefix = "dpapi:";
        const int CryptProtectUiForbidden = 0x1;

        [StructLayout(LayoutKind.Sequential)]
        struct DATA_BLOB { public int cbData; public IntPtr pbData; }

        [DllImport("crypt32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        static extern bool CryptProtectData(
            ref DATA_BLOB pDataIn, string szDataDescr, IntPtr pOptionalEntropy,
            IntPtr pvReserved, IntPtr pPromptStruct, int dwFlags, out DATA_BLOB pDataOut);

        [DllImport("crypt32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        static extern bool CryptUnprotectData(
            ref DATA_BLOB pDataIn, IntPtr ppszDataDescr, IntPtr pOptionalEntropy,
            IntPtr pvReserved, IntPtr pPromptStruct, int dwFlags, out DATA_BLOB pDataOut);

        [DllImport("kernel32.dll")]
        static extern IntPtr LocalFree(IntPtr hMem);

        public static string Encrypt(string plain)
        {
            if (string.IsNullOrEmpty(plain) || plain.StartsWith(Prefix, StringComparison.Ordinal)) return plain ?? "";
            byte[] raw = Encoding.UTF8.GetBytes(plain);
            IntPtr inPtr = Marshal.AllocHGlobal(raw.Length);
            try
            {
                Marshal.Copy(raw, 0, inPtr, raw.Length);
                var inBlob = new DATA_BLOB { cbData = raw.Length, pbData = inPtr };
                if (CryptProtectData(ref inBlob, null, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, CryptProtectUiForbidden, out var outBlob)
                    && outBlob.pbData != IntPtr.Zero)
                {
                    try
                    {
                        byte[] enc = new byte[outBlob.cbData];
                        Marshal.Copy(outBlob.pbData, enc, 0, outBlob.cbData);
                        return Prefix + Convert.ToBase64String(enc);
                    }
                    finally { LocalFree(outBlob.pbData); }
                }
            }
            catch { }
            finally { Marshal.FreeHGlobal(inPtr); }
            return plain;
        }

        public static string Decrypt(string stored)
        {
            if (string.IsNullOrEmpty(stored)) return "";
            if (!stored.StartsWith(Prefix, StringComparison.Ordinal)) return stored;
            try
            {
                byte[] raw = Convert.FromBase64String(stored.Substring(Prefix.Length));
                IntPtr inPtr = Marshal.AllocHGlobal(raw.Length);
                try
                {
                    Marshal.Copy(raw, 0, inPtr, raw.Length);
                    var inBlob = new DATA_BLOB { cbData = raw.Length, pbData = inPtr };
                    if (CryptUnprotectData(ref inBlob, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, CryptProtectUiForbidden, out var outBlob)
                        && outBlob.pbData != IntPtr.Zero)
                    {
                        try
                        {
                            byte[] dec = new byte[outBlob.cbData];
                            Marshal.Copy(outBlob.pbData, dec, 0, outBlob.cbData);
                            return Encoding.UTF8.GetString(dec);
                        }
                        finally { LocalFree(outBlob.pbData); }
                    }
                }
                finally { Marshal.FreeHGlobal(inPtr); }
            }
            catch { }
            return "";
        }
    }

    public static class SettingsStore
    {
        const int CurrentSchema = 9;

        /// <summary>启动时把旧配置里的“频段策略”从 Global 迁移成了 Same（引擎启动后写一条日志告知用户）。</summary>
        public static bool BandPolicyMigrated;

        /// <summary>启动时把旧配置里的“联网检测”改成了默认开启（引擎启动后写一条日志告知用户）。</summary>
        public static bool InternetCheckMigrated;

        static readonly object Lk = new object();

        static string Dir =>
            Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData), "WifiPriority");

        static string FilePath => Path.Combine(Dir, "settings.json");

        public static AppSettings Load()
        {
            try
            {
                if (File.Exists(FilePath))
                {
                    var s = JsonSerializer.Deserialize<AppSettings>(File.ReadAllText(FilePath));
                    if (s != null)
                    {
                        if (s.Priorities == null) s.Priorities = new List<string>();
                        if (s.CampusAuth == null) s.CampusAuth = new CampusAuthConfig();
                        if (s.SchemaVersion < CurrentSchema)
                        {
                            if (s.SchemaVersion < 2)
                            {
                                // v1.1.1：毫秒级切换，旧版的 10 秒/2 次/60 秒默认值会拖慢切换
                                s.ScanIntervalSec = 3;
                                s.ConfirmMs = 400;
                                s.CooldownSec = 8;
                            }
                            if (s.BandPolicy == "Global")
                            {
                                s.BandPolicy = "Same";
                                BandPolicyMigrated = true;
                            }
                            if (s.SchemaVersion < 4 && !s.InternetCheck)
                            {
                                s.InternetCheck = true;
                                InternetCheckMigrated = true;
                            }
                            if (s.SchemaVersion < 5)
                            {
                                if (s.StallMs == 1500) s.StallMs = 1000;
                                if (s.HeartbeatMs == 2000) s.HeartbeatMs = 1500;
                                if (s.DiscGraceMs == 1200) s.DiscGraceMs = 400;
                            }
                            if (s.SchemaVersion < 6 && s.WanIntervalSec == 8) s.WanIntervalSec = 4;
                            if (s.SchemaVersion < 8 && s.HuntScanMs == 1500) s.HuntScanMs = 1000;
                            if (s.SchemaVersion < 9 && (s.DiscGraceMs == 400 || s.DiscGraceMs == 1200)) s.DiscGraceMs = 80;
                            s.SchemaVersion = CurrentSchema;
                        }
                        s.CampusAuth.Password = DpapiHelper.Decrypt(s.CampusAuth.Password);
                        Sanitize(s);
                        return s;
                    }
                }
            }
            catch { }
            return new AppSettings { SchemaVersion = CurrentSchema };
        }

        static int Clamp(int v, int lo, int hi) => v < lo ? lo : (v > hi ? hi : v);

        /// <summary>把 v1.1.8 新增的各项限制在合法范围内（与 Tauri 版 Settings::sanitize 一致）。</summary>
        static void Sanitize(AppSettings s)
        {
            s.StallMs = Clamp(s.StallMs, 500, 10000);
            s.HeartbeatMs = Clamp(s.HeartbeatMs, 500, 30000);
            s.WanIntervalSec = Clamp(s.WanIntervalSec, 2, 120);
            s.WanTimeoutMs = Clamp(s.WanTimeoutMs, 300, 5000);
            s.IpWaitMs = Clamp(s.IpWaitMs, 2000, 30000);
            s.DiscGraceMs = Clamp(s.DiscGraceMs, 0, 5000);
            if (s.HuntScanMs != 0) s.HuntScanMs = Clamp(s.HuntScanMs, 300, 10000);
            if (s.CampusAuth == null) s.CampusAuth = new CampusAuthConfig();
            s.CampusAuth.Sanitize();
        }

        public static void Save(AppSettings s)
        {
            lock (Lk)
            {
                try
                {
                    Directory.CreateDirectory(Dir);
                    // 序列化前对密码做 DPAPI 加密，避免明文落盘，同时不修改内存里的明文
                    string plainPwd = s.CampusAuth?.Password ?? "";
                    if (s.CampusAuth != null) s.CampusAuth.Password = DpapiHelper.Encrypt(plainPwd);
                    string json;
                    try
                    {
                        json = JsonSerializer.Serialize(s, new JsonSerializerOptions { WriteIndented = true });
                    }
                    finally
                    {
                        if (s.CampusAuth != null) s.CampusAuth.Password = plainPwd;
                    }
                    File.WriteAllText(FilePath, json);
                }
                catch { }
            }
        }
    }
}
