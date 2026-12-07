using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text.Json;
using Microsoft.Win32;

namespace WattLite;

/// <summary>
/// 系统代理绕过管理：
/// 当用户同时运行 Clash / v2rayN 等开启了 Windows 系统代理（如 127.0.0.1:7877）的工具时，
/// 浏览器与 Steam 内嵌浏览器会直接把请求发往系统代理而绕过 hosts，导致 WattLite 加速失效。
/// 本类将加速域名以精简通配规则写入当前用户的 ProxyOverride，并在停止/退出或崩溃重启后干净还原。
/// </summary>
internal static class SystemProxyBypass
{
    const string InternetSettingsKey = @"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    const int InternetOptionRefresh = 37;
    const int InternetOptionSettingsChanged = 39;

    static readonly object Gate = new();
    static List<string> _activePatterns = new();

    static string StateFilePath => Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
        "WattLite", "proxy_bypass.json");

    [DllImport("wininet.dll", SetLastError = true)]
    static extern bool InternetSetOption(IntPtr hInternet, int dwOption, IntPtr lpBuffer, int dwBufferLength);

    public sealed record ProxyStatus(bool Enabled, string Server, bool BypassApplied, int PatternCount);

    public static ProxyStatus GetStatus()
    {
        lock (Gate)
        {
            var (enabled, server, currentOverride) = ReadSystemProxy();
            var applied = enabled && _activePatterns.Count > 0 &&
                          AllPatternsPresent(SplitOverride(currentOverride), _activePatterns);
            return new ProxyStatus(enabled, server, applied, _activePatterns.Count);
        }
    }

    /// <summary>
    /// 若系统代理已启用，将加速域名的绕过规则合并写入 ProxyOverride；
    /// 若系统代理未启用，则仅清理上次残留（如有）。
    /// </summary>
    public static ProxyStatus Apply(IEnumerable<string> hostsDomains)
    {
        lock (Gate)
        {
            var patterns = BuildCompactPatterns(hostsDomains);
            _activePatterns = patterns;
            return EnsureAppliedCore(patterns, logWhenNoProxy: true);
        }
    }

    /// <summary>
    /// 运行期间周期性巡检：若用户切换 Clash 导致 ProxyOverride 被覆盖，自动补回绕过规则。
    /// 绝不修改 ProxyEnable / ProxyServer。
    /// </summary>
    public static void RefreshIfNeeded()
    {
        lock (Gate)
        {
            if (_activePatterns.Count == 0) return;
            EnsureAppliedCore(_activePatterns, logWhenNoProxy: false);
        }
    }

    /// <summary>停止/退出/启动恢复时，从 ProxyOverride 中移除此前由 WattLite 写入的条目。</summary>
    public static void Restore()
    {
        lock (Gate)
        {
            var added = LoadPersistedAdded();
            _activePatterns = new List<string>();
            if (added.Count == 0) return;

            try
            {
                using var key = Registry.CurrentUser.OpenSubKey(InternetSettingsKey, writable: true);
                if (key != null)
                {
                    var current = key.GetValue("ProxyOverride") as string ?? "";
                    var entries = SplitOverride(current);
                    var removeSet = new HashSet<string>(added, StringComparer.OrdinalIgnoreCase);
                    var remaining = entries.Where(e => !removeSet.Contains(e)).ToList();

                    if (remaining.Count != entries.Count)
                    {
                        key.SetValue("ProxyOverride", string.Join(";", remaining), RegistryValueKind.String);
                        NotifyWinInet();
                        Log.Write($"已从系统代理绕过列表还原 {entries.Count - remaining.Count} 条规则");
                    }
                }
            }
            catch (Exception ex)
            {
                Log.Write("还原系统代理绕过列表失败: " + ex.Message);
            }
            finally
            {
                DeletePersistedState();
            }
        }
    }

    static ProxyStatus EnsureAppliedCore(List<string> patterns, bool logWhenNoProxy)
    {
        try
        {
            var (enabled, server, currentOverride) = ReadSystemProxy();
            if (!enabled || string.IsNullOrWhiteSpace(server))
            {
                if (logWhenNoProxy)
                    Log.Write("未检测到启用的系统代理，直接使用 hosts 加速");
                return new ProxyStatus(false, "", false, patterns.Count);
            }

            var existing = SplitOverride(currentOverride);
            var existingSet = new HashSet<string>(existing, StringComparer.OrdinalIgnoreCase);
            var toAdd = patterns.Where(p => !existingSet.Contains(p)).ToList();

            if (toAdd.Count == 0)
                return new ProxyStatus(true, server, true, patterns.Count);

            // 记录累计新增过的条目，确保即使经过多次补写也能在退出时完整还原
            var persisted = new HashSet<string>(LoadPersistedAdded(), StringComparer.OrdinalIgnoreCase);
            foreach (var item in toAdd) persisted.Add(item);

            // 保持 <local> 在末尾（WinINet 约定）
            var hasLocal = existing.RemoveAll(e => string.Equals(e, "<local>", StringComparison.OrdinalIgnoreCase)) > 0;
            existing.AddRange(toAdd);
            if (hasLocal) existing.Add("<local>");

            using var key = Registry.CurrentUser.OpenSubKey(InternetSettingsKey, writable: true);
            if (key == null)
                return new ProxyStatus(true, server, false, patterns.Count);

            key.SetValue("ProxyOverride", string.Join(";", existing), RegistryValueKind.String);
            SavePersistedAdded(persisted);
            NotifyWinInet();

            Log.Write($"检测到系统代理 ({server})，已写入 {toAdd.Count} 条代理绕过规则（ProxyOverride）");
            return new ProxyStatus(true, server, true, patterns.Count);
        }
        catch (Exception ex)
        {
            Log.Write("写入系统代理绕过列表失败: " + ex.Message);
            return new ProxyStatus(false, "", false, patterns.Count);
        }
    }

    /// <summary>
    /// 把 hosts 域名列表折叠为精简的 WinINet/Chromium ProxyOverride 规则，
    /// 既覆盖全部加速域名，又避免 ProxyOverride 过长（控制在 1KB 以内），
    /// 同时绝不把通用公共 CDN（如 akamaihd.net / cloudfront.net）宽泛通配。
    /// </summary>
    internal static List<string> BuildCompactPatterns(IEnumerable<string> hostsDomains)
    {
        // 只对专属于加速目标服务的根域折叠为通配符，不触碰 akamaihd.net 等公共 CDN 根域
        var collapsibleRoots = new[]
        {
            "steampowered.com",
            "steamcommunity.com",
            "steamstatic.com",
            "github.com",
            "githubassets.com",
            "githubusercontent.com",
            "github.io",
            "twitch.tv",
            "twitchcdn.net",
            "nexusmods.com",
            "nexus-cdn.com",
            "fandom.com",
        };

        var result = new SortedSet<string>(StringComparer.OrdinalIgnoreCase);
        var usedRoots = new HashSet<string>(StringComparer.OrdinalIgnoreCase);

        foreach (var raw in hostsDomains)
        {
            var domain = raw?.Trim().TrimEnd('.');
            if (string.IsNullOrEmpty(domain)) continue;

            var matchedRoot = collapsibleRoots.FirstOrDefault(root =>
                domain.Equals(root, StringComparison.OrdinalIgnoreCase) ||
                domain.EndsWith("." + root, StringComparison.OrdinalIgnoreCase));

            if (matchedRoot != null)
            {
                if (domain.Equals(matchedRoot, StringComparison.OrdinalIgnoreCase))
                    result.Add(matchedRoot);
                else
                    usedRoots.Add(matchedRoot);
            }
            else
            {
                result.Add(domain);
            }
        }

        foreach (var root in usedRoots)
            result.Add("*." + root);

        return result.ToList();
    }

    static (bool enabled, string server, string proxyOverride) ReadSystemProxy()
    {
        using var key = Registry.CurrentUser.OpenSubKey(InternetSettingsKey, writable: false);
        if (key == null) return (false, "", "");
        var enableObj = key.GetValue("ProxyEnable");
        var enabled = enableObj is int i && i != 0;
        var server = key.GetValue("ProxyServer") as string ?? "";
        var proxyOverride = key.GetValue("ProxyOverride") as string ?? "";
        return (enabled, server.Trim(), proxyOverride);
    }

    static List<string> SplitOverride(string raw)
        => string.IsNullOrWhiteSpace(raw)
            ? new List<string>()
            : raw.Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries).ToList();

    static bool AllPatternsPresent(List<string> existing, List<string> patterns)
    {
        var set = new HashSet<string>(existing, StringComparer.OrdinalIgnoreCase);
        return patterns.All(set.Contains);
    }

    static void NotifyWinInet()
    {
        InternetSetOption(IntPtr.Zero, InternetOptionSettingsChanged, IntPtr.Zero, 0);
        InternetSetOption(IntPtr.Zero, InternetOptionRefresh, IntPtr.Zero, 0);
    }

    static List<string> LoadPersistedAdded()
    {
        try
        {
            if (!File.Exists(StateFilePath)) return new List<string>();
            var json = File.ReadAllText(StateFilePath);
            return JsonSerializer.Deserialize<List<string>>(json) ?? new List<string>();
        }
        catch
        {
            return new List<string>();
        }
    }

    static void SavePersistedAdded(IEnumerable<string> items)
    {
        try
        {
            var dir = Path.GetDirectoryName(StateFilePath);
            if (!string.IsNullOrEmpty(dir)) Directory.CreateDirectory(dir);
            File.WriteAllText(StateFilePath, JsonSerializer.Serialize(items.OrderBy(x => x, StringComparer.OrdinalIgnoreCase).ToList()));
        }
        catch (Exception ex)
        {
            Log.Write("保存代理绕过状态失败: " + ex.Message);
        }
    }

    static void DeletePersistedState()
    {
        try
        {
            if (File.Exists(StateFilePath)) File.Delete(StateFilePath);
        }
        catch { }
    }
}
