using System;
using System.IO;
using System.Text;

namespace WattLite;

internal static class Log
{
    const long MaxLogBytes = 2 * 1024 * 1024; // 超过 2MB 自动轮转，避免日志无限膨胀

    static readonly object Gate = new();
    static bool _initialized;

    public static string FilePath { get; } = Path.Combine(AppContext.BaseDirectory, "WattLite.log");

    public static bool VerboseAcceleratorLog { get; } =
        string.Equals(Environment.GetEnvironmentVariable("WATTLITE_VERBOSE_LOG"), "1", StringComparison.Ordinal);

    public static void Write(string message)
    {
        try
        {
            lock (Gate)
            {
                if (!_initialized)
                {
                    _initialized = true;
                    RotateIfNeeded();
                }
                else if (File.Exists(FilePath) && new FileInfo(FilePath).Length > MaxLogBytes)
                {
                    RotateIfNeeded();
                }

                File.AppendAllText(FilePath, $"[{DateTime.Now:yyyy-MM-dd HH:mm:ss.fff}] {message}{Environment.NewLine}", Encoding.UTF8);
            }
        }
        catch
        {
            // 日志失败不影响主流程
        }
    }

    static void RotateIfNeeded()
    {
        try
        {
            if (!File.Exists(FilePath)) return;
            var info = new FileInfo(FilePath);
            if (info.Length <= MaxLogBytes) return;

            var backup = FilePath + ".old";
            if (File.Exists(backup)) File.Delete(backup);
            File.Move(FilePath, backup);
        }
        catch
        {
            // 轮转失败忽略
        }
    }
}
