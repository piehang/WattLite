using System;
using System.Collections.Generic;
using System.Text;
using System.Text.Json;
using BD.WTTS.Enums;
using BD.WTTS.Models;

namespace WattLite;

/// <summary>
/// 从内置 domains.json 生成加速项目（仅保留游戏相关分组，自动跳过需要官方令牌的服务端代理项及已禁用项）。
/// 数据来源：官方 LOCAL_ACCELERATE.json（MessagePack + LZ4）解码后的精简与维护结果。
/// </summary>
internal static class DomainCatalog
{
    static readonly HashSet<string> GameGroups = new(StringComparer.OrdinalIgnoreCase)
    {
        "Steam 服务",
        "Twitch 直播",
        "Origin",
        "Uplay",
        "Roblox",
        "Nexus Mods",
        "Mod.io",
        "Github",
    };

    public static IReadOnlyList<AccelerateProjectDTO> Load()
    {
        using var stream = typeof(DomainCatalog).Assembly.GetManifestResourceStream("WattLite.domains.json")
            ?? throw new InvalidOperationException("缺少内置域名数据 domains.json");
        using var doc = JsonDocument.Parse(stream);

        var result = new List<AccelerateProjectDTO>();
        var skippedServerProxy = 0;
        var skippedDisabled = 0;

        foreach (var group in doc.RootElement.EnumerateArray())
        {
            var groupName = group.GetProperty("name").GetString() ?? "";
            if (!GameGroups.Contains(groupName)) continue;

            foreach (var item in group.GetProperty("items").EnumerateArray())
            {
                if (item.TryGetProperty("disabled", out var disabledProp) && disabledProp.GetBoolean())
                {
                    skippedDisabled++;
                    continue;
                }

                var proxyType = (ProxyType)item.GetProperty("proxyType").GetInt32();
                // ProxyType.ServerAccelerate (4) 依赖官方登录态 ServerSideProxyToken，无令牌时强行劫持 hosts 会返回 406/断连
                if (proxyType == ProxyType.ServerAccelerate)
                {
                    skippedServerProxy++;
                    continue;
                }

                var dto = new AccelerateProjectDTO
                {
                    Name = item.GetProperty("name").GetString() ?? "",
                    Port = (ushort)item.GetProperty("port").GetInt32(),
                    MatchDomainNames = item.GetProperty("match").GetString() ?? "",
                    ForwardDomainNames = item.GetProperty("forward").GetString() ?? "",
                    IgnoreSSLCertVerification = item.GetProperty("ignoreSsl").GetBoolean(),
                    FakeServerName = item.GetProperty("fakeServerName").GetString(),
                    ProxyType = proxyType,
                    ListenDomainNames = item.GetProperty("listen").GetString() ?? "",
                    Checked = true,
                    Id = Guid.NewGuid(),
                    Order = result.Count,
                    Version = "1.1.0",
                };
                result.Add(dto);
            }
        }

        Log.Write($"加载加速项目 {result.Count} 个（跳过服务端令牌项 {skippedServerProxy} 个、失效/禁用项 {skippedDisabled} 个）");
        return result;
    }

    /// <summary>
    /// 收集用于写入 hosts 的具体域名（去重、去空）。
    /// 同时收集 MatchDomainNames 与 ListenDomainNames：许多规则（如 Twitch / GitHub UserContent / NexusMods）
    /// 的 match 为通配符（*.twitch.tv），具体子域名（www.twitch.tv、raw.githubusercontent.com 等）列在 listen 中。
    /// </summary>
    public static List<string> CollectHostsDomains(IReadOnlyList<AccelerateProjectDTO> projects)
    {
        var set = new SortedSet<string>(StringComparer.OrdinalIgnoreCase);
        foreach (var p in projects)
        {
            if (!p.Checked) continue;
            AddConcreteDomains(set, p.DomainNamesArray);
            if (!string.IsNullOrWhiteSpace(p.ListenDomainNames))
                AddConcreteDomains(set, p.ListenDomainNames.Split(';', StringSplitOptions.RemoveEmptyEntries));
        }
        return new List<string>(set);
    }

    static void AddConcreteDomains(ISet<string> target, IEnumerable<string> rawDomains)
    {
        if (rawDomains == null) return;
        foreach (var d in rawDomains)
        {
            if (string.IsNullOrWhiteSpace(d)) continue;
            var domain = d.Trim();
            // 去掉路径后缀（如 google.com/recaptcha），跳过通配符（hosts 不支持 *）
            var slash = domain.IndexOf('/');
            if (slash >= 0) domain = domain[..slash];
            if (string.IsNullOrEmpty(domain) || domain.Contains('*')) continue;
            target.Add(domain);
        }
    }

    public static string Describe(IReadOnlyList<AccelerateProjectDTO> projects)
    {
        var sb = new StringBuilder();
        foreach (var p in projects)
            sb.AppendLine($"  {p.Name} :{p.Port} [{p.ProxyType}] {p.MatchDomainNames}");
        return sb.ToString();
    }
}
