using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Threading.Tasks;
using BD.WTTS.Enums;
using BD.WTTS.Models;
using BD.WTTS.Services;
using dotnetCampus.Ipc.CompilerServices.GeneratedProxies;
using dotnetCampus.Ipc.Context;
using dotnetCampus.Ipc.Pipes;

namespace WattLite;

/// <summary>
/// 拉起官方加速器子进程，并通过 IPC 通知其开始/停止反向代理。
/// 架构：父进程（本程序）建管道 ipc_xxx 作为服务端 → 以 3 个参数启动 Steam++.Accelerator.exe
/// → 子进程建管道 ipc_xxx_Accelerator 并反连父进程 → 父进程 GetAndConnectToPeerAsync 连上子进程
/// → CreateIpcProxy&lt;IReverseProxyService&gt;() → StartProxyAsync(settings)。
/// </summary>
internal sealed class AcceleratorSession
{
    const string ModuleName = "Accelerator";
    const string DefaultDohAddress = "https://223.5.5.5/dns-query";

    Process _child;
    IpcProvider _ipc;
    IReverseProxyService _proxy;
    string _pipeName;
    IReadOnlyList<AccelerateProjectDTO> _projects;
    bool _logAccContinuation = true;

    public bool IsRunning { get; private set; }
    public SystemProxyBypass.ProxyStatus LastProxyStatus { get; private set; } = new(false, "", false, 0);

    public static string AcceleratorExePath => Path.Combine(AppContext.BaseDirectory, "Accelerator", "Steam++.Accelerator.exe");

    static string WattLiteRoot => Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
        "WattLite");

    static string LegacyStoreLocalState => Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
        "Packages", "4651ED44255E.47979655102CE_k6txddmbb6c52", "LocalState");

    public async Task StartAsync()
    {
        if (IsRunning) return;
        if (!File.Exists(AcceleratorExePath))
            throw new FileNotFoundException("未找到加速器子进程", AcceleratorExePath);

        _projects = DomainCatalog.Load();
        if (_projects.Count == 0)
            throw new InvalidOperationException("加速项目为空");

        var appData = Path.Combine(WattLiteRoot, "Data");
        var cacheDir = Path.Combine(WattLiteRoot, "Cache");
        MigrateLegacyCertificateIfNeeded(appData);

        try
        {
            _pipeName = "ipc_" + Guid.NewGuid().ToString("N");
            Log.Write($"创建 IPC 管道服务端: {_pipeName}");

            var config = new IpcConfiguration();
            _ipc = new IpcProvider(_pipeName, config);
            _ipc.StartServer();

            var argument = SubProcessArgs.Create(appData, cacheDir);
            var dotnetRoot = DotNetRuntime.Locate()
                ?? throw new DirectoryNotFoundException("未找到 .NET 10 运行时，请安装 Watt Toolkit，或将 dotnet 运行时目录放到本程序目录下的 dotnet 文件夹");
            Log.Write("子进程 DOTNET_ROOT = " + dotnetRoot);

            var psi = new ProcessStartInfo(AcceleratorExePath)
            {
                UseShellExecute = false,
                WorkingDirectory = Path.GetDirectoryName(AcceleratorExePath),
                CreateNoWindow = true,
                RedirectStandardOutput = true,
                RedirectStandardError = true,
            };
            psi.Environment["DOTNET_ROOT"] = dotnetRoot;
            psi.Environment["DOTNET_ROOT_X64"] = dotnetRoot;
            psi.Environment["DOTNET_MULTILEVEL_LOOKUP"] = "0";
            psi.ArgumentList.Add(_pipeName);
            psi.ArgumentList.Add(Environment.ProcessId.ToString());
            psi.ArgumentList.Add(argument);

            _logAccContinuation = true;
            _child = new Process { StartInfo = psi, EnableRaisingEvents = true };
            _child.OutputDataReceived += (_, e) => OnAcceleratorOutput(e.Data);
            _child.ErrorDataReceived += (_, e) => { if (!string.IsNullOrWhiteSpace(e.Data)) Log.Write("[acc:err] " + e.Data); };
            _child.Exited += (_, _) => Log.Write($"加速器进程退出，ExitCode={TryGetExitCode()}");
            _child.Start();
            _child.BeginOutputReadLine();
            _child.BeginErrorReadLine();
            Log.Write($"已启动加速器子进程 PID={_child.Id}");

            var peerName = _pipeName + "_" + ModuleName;
            var connectTask = _ipc.GetAndConnectToPeerAsync(peerName);
            var completed = await Task.WhenAny(connectTask, Task.Delay(TimeSpan.FromSeconds(30)));
            if (completed != connectTask)
                throw new TimeoutException("连接加速器子进程 IPC 超时（30s）");
            var peer = await connectTask;
            Log.Write("已连接加速器 IPC 对端: " + peerName);

            _proxy = _ipc.CreateIpcProxy<IReverseProxyService>(peer);

            // 优先使用 IPv6 双栈监听 [::]（Windows Kestrel 自动同时接受 IPv4 127.0.0.1 与 IPv6 ::1），
            // 失败时自动回退到纯 IPv4 0.0.0.0。
            var dualStack = Socket.OSSupportsIPv6;
            var proxyIp = dualStack ? "::" : "0.0.0.0";
            var result = await StartProxyWithIpAsync(proxyIp);
            if (result.Code != StartProxyResultCode.Ok && dualStack)
            {
                Log.Write($"双栈监听 [{proxyIp}] 失败（{result.Code}），回退到纯 IPv4 (0.0.0.0)");
                dualStack = false;
                proxyIp = "0.0.0.0";
                result = await StartProxyWithIpAsync(proxyIp);
            }
            if (result.Code != StartProxyResultCode.Ok)
                throw new InvalidOperationException($"启动反向代理失败: {result.Code} {result.Exception?.Message}");

            var domains = DomainCatalog.CollectHostsDomains(_projects);
            HostsFile.Apply(domains, includeIpv6: dualStack);
            Log.Write($"hosts 已写入 {domains.Count} 个域名（{(dualStack ? "IPv4 127.0.0.1 + IPv6 ::1 双栈" : "仅 IPv4 127.0.0.1")}）");

            LastProxyStatus = SystemProxyBypass.Apply(domains);
            IsRunning = true;
        }
        catch
        {
            await CleanupFailedStartAsync();
            throw;
        }
    }

    public async Task StopAsync()
    {
        if (!IsRunning && _child == null) return;

        try
        {
            if (_proxy != null)
            {
                // 子进程可能已异常退出，IPC 调用会一直挂着，这里限时 8 秒
                var stopTask = Task.Run(async () => await _proxy.StopProxyAsync());
                if (await Task.WhenAny(stopTask, Task.Delay(TimeSpan.FromSeconds(8))) != stopTask)
                {
                    Log.Write("StopProxyAsync 超时（子进程可能已失联），强制结束");
                }
                else
                {
                    await stopTask;
                    Log.Write("StopProxyAsync 完成");
                }
            }
        }
        catch (Exception ex) { Log.Write("StopProxyAsync 异常: " + ex.Message); }

        try { HostsFile.Remove(); Log.Write("hosts 已清理"); }
        catch (Exception ex) { Log.Write("清理 hosts 失败: " + ex.Message); }

        try { SystemProxyBypass.Restore(); }
        catch (Exception ex) { Log.Write("还原代理绕过失败: " + ex.Message); }

        DisposeChildAndIpc();
        LastProxyStatus = new SystemProxyBypass.ProxyStatus(false, "", false, 0);
        IsRunning = false;
    }

    async Task CleanupFailedStartAsync()
    {
        try { HostsFile.Remove(); } catch { }
        try { SystemProxyBypass.Restore(); } catch { }
        try
        {
            if (_proxy != null)
            {
                var stopTask = Task.Run(async () => await _proxy.StopProxyAsync());
                await Task.WhenAny(stopTask, Task.Delay(TimeSpan.FromSeconds(3)));
            }
        }
        catch { }
        DisposeChildAndIpc();
        IsRunning = false;
    }

    void DisposeChildAndIpc()
    {
        try
        {
            if (_child is { HasExited: false }) _child.Kill(entireProcessTree: true);
        }
        catch (Exception ex) { Log.Write("结束子进程失败: " + ex.Message); }

        try { _child?.Dispose(); } catch { }
        try { (_ipc as IDisposable)?.Dispose(); } catch { }

        _proxy = null;
        _child = null;
        _ipc = null;
    }

    void OnAcceleratorOutput(string line)
    {
        if (string.IsNullOrWhiteSpace(line)) return;

        if (Log.VerboseAcceleratorLog)
        {
            Log.Write("[acc:out] " + line);
            return;
        }

        // 保留启动监听、告警与错误日志，过滤逐条 HTTP 200/304 刷屏，避免日志无限膨胀
        if (line.StartsWith("info:", StringComparison.Ordinal))
        {
            _logAccContinuation =
                line.Contains("KestrelServerOptEx", StringComparison.Ordinal) ||
                line.Contains("Microsoft.Hosting.Lifetime", StringComparison.Ordinal);
            if (_logAccContinuation)
                Log.Write("[acc:out] " + line);
            return;
        }

        if (line.StartsWith("warn:", StringComparison.Ordinal) ||
            line.StartsWith("fail:", StringComparison.Ordinal) ||
            line.StartsWith("crit:", StringComparison.Ordinal) ||
            !char.IsWhiteSpace(line[0]))
        {
            _logAccContinuation = true;
            Log.Write("[acc:out] " + line);
            return;
        }

        if (_logAccContinuation)
            Log.Write("[acc:out] " + line);
    }

    static void MigrateLegacyCertificateIfNeeded(string appData)
    {
        try
        {
            var targetDir = Path.Combine(appData, "Plugins", "Accelerator");
            var targetPfx = Path.Combine(targetDir, "SteamTools.Certificate.pfx");
            if (File.Exists(targetPfx)) return;

            var legacyDir = Path.Combine(LegacyStoreLocalState, "Plugins", "Accelerator");
            var legacyPfx = Path.Combine(legacyDir, "SteamTools.Certificate.pfx");
            if (!File.Exists(legacyPfx)) return;

            Directory.CreateDirectory(targetDir);
            File.Copy(legacyPfx, targetPfx, overwrite: false);

            var legacyCer = Path.Combine(legacyDir, "SteamTools.Certificate.cer");
            var targetCer = Path.Combine(targetDir, "SteamTools.Certificate.cer");
            if (File.Exists(legacyCer) && !File.Exists(targetCer))
                File.Copy(legacyCer, targetCer, overwrite: false);

            Log.Write("已迁移已有根证书到独立数据目录: " + targetDir);
        }
        catch (Exception ex)
        {
            Log.Write("迁移历史证书跳过: " + ex.Message);
        }
    }

    int TryGetExitCode()
    {
        try { return _child?.ExitCode ?? -1; } catch { return -1; }
    }

    async Task<StartProxyResult> StartProxyWithIpAsync(string proxyIp)
    {
        var settings = BuildSettings(_projects, proxyIp);
        var payload = MemoryPack.MemoryPackSerializer.Serialize(settings);
        Log.Write($"ReverseProxySettings 序列化 {payload.Length} 字节（ProxyIp={proxyIp}，DoH={DefaultDohAddress}）");
        var result = await _proxy.StartProxyAsync(payload);
        Log.Write("StartProxyAsync 返回: " + result.Code);
        return result;
    }

    static ReverseProxySettings BuildSettings(IReadOnlyList<AccelerateProjectDTO> projects, string proxyIp) => new(
        projects,
        null,
        false,
        false,
        (ushort)26561,
        proxyIp,
        ProxyMode.Hosts,
        false,
        false,
        true,
        false,
        (ushort)0,
        false,
        ExternalProxyType.Socks5,
        null,
        (ushort)0,
        null,
        null,
        "223.5.5.5",
        false,
        true,
        DefaultDohAddress,
        null);
}
