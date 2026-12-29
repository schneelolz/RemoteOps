using System.Globalization;

namespace RemoteOps.Desktop;

/// <summary>界面中英文切换与轻量文案本地化；非中文系统默认英文，支持 REMOTEOPS_LANG 环境变量与本机偏好覆盖。</summary>
internal static class DesktopStrings
{
    private static string current = ResolveInitialLanguage();

    /// <summary>界面语言切换后触发，供主窗口与实时桌面窗口刷新静态标签。</summary>
    internal static event Action? Changed;

    /// <summary>当前生效语言代码（"en" 或 "zh"）。</summary>
    internal static string Current => current;

    /// <summary>当前是否处于英文界面。</summary>
    internal static bool IsEnglish => current == "en";

    /// <summary>按当前语言返回对应文案。</summary>
    internal static string T(string zh, string en) => IsEnglish ? en : zh;

    /// <summary>规范化语言标记；无法识别时返回 null。</summary>
    internal static string? Normalize(string? value)
    {
        if (string.IsNullOrWhiteSpace(value)) return null;
        var trimmed = value.Trim().ToLowerInvariant();
        if (trimmed is "en" or "en-us" or "en-gb" || trimmed.StartsWith("en-", StringComparison.Ordinal) || trimmed.StartsWith("en_", StringComparison.Ordinal))
            return "en";
        if (trimmed is "zh" or "zh-cn" or "zh-tw" or "zh-hk" or "zh-sg" || trimmed.StartsWith("zh-", StringComparison.Ordinal) || trimmed.StartsWith("zh_", StringComparison.Ordinal))
            return "zh";
        return null;
    }

    private static string ResolveInitialLanguage()
    {
        if (Normalize(Environment.GetEnvironmentVariable("REMOTEOPS_LANG")) is { } envLang)
            return envLang;
        if (Normalize(DesktopPreferences.Load().Language) is { } savedLang)
            return savedLang;
        return CultureInfo.CurrentUICulture.TwoLetterISOLanguageName.Equals("zh", StringComparison.OrdinalIgnoreCase)
            ? "zh"
            : "en";
    }

    /// <summary>重新按当前环境变量、已保存偏好与系统语言同步生效语言。</summary>
    internal static void Reload()
    {
        Apply(ResolveInitialLanguage());
    }

    /// <summary>切换当前界面语言并通知所有已打开窗口刷新。</summary>
    internal static void Apply(string? choice)
    {
        var next = Normalize(choice) ?? ResolveInitialLanguage();
        if (next == current) return;
        current = next;
        Changed?.Invoke();
    }

    /// <summary>将底层控制器发来的常见状态与线路中文提示映射为英文展示；非英文模式或未命中时保持原文。</summary>
    internal static string TranslateBackendText(string? text)
    {
        if (!IsEnglish || string.IsNullOrWhiteSpace(text)) return text ?? "";
        var value = text.Trim();
        return value switch
        {
            "观察模式" => "View-only mode",
            "控制模式" => "Human control active",
            "正在切换至控制" => "Switching to control…",
            "正在切回观察" => "Returning to view-only…",
            "中继连接" => "Relayed",
            "TCP 中继" => "TCP relay",
            "TCP 中继 · 正在尝试局域网直连" => "TCP relay · Probing LAN direct",
            "TCP 中继 · 本机没有可用私网端点" => "TCP relay · No local private endpoint",
            "TCP 中继 · CrossDesk 协商中断" => "TCP relay · CrossDesk negotiation stopped",
            "TCP 中继 · MiniRTC 协商中断" => "TCP relay · MiniRTC negotiation stopped",
            "TCP 中继 · 对端已结束 CrossDesk" => "TCP relay · Peer ended CrossDesk",
            "CrossDesk · TURN 中继" => "CrossDesk · TURN relay",
            "CrossDesk · 直连" => "CrossDesk · Direct",
            "MiniRTC · TURN/UDP 中继" => "MiniRTC · TURN/UDP relay",
            "Relay 已连接" => "Relay connected",
            "Relay 正在重连" => "Reconnecting to relay",
            "Relay 控制连接已断开" => "Relay control connection lost",
            "中继视频连接已关闭" => "Relay video stream closed",
            "中继视频连接已结束" => "Relay video stream ended",
            "人工会话组件无法启动" => "Unable to start desktop session core",
            "请求未发送，请检查控制连接" => "Request not sent; check the control connection",
            "当前授权或在途任务暂不允许切换至控制模式" => "Control mode is not allowed right now",
            _ => TranslateBackendPrefix(value)
        };
    }

    private static string TranslateBackendPrefix(string value)
    {
        if (value.StartsWith("局域网直连", StringComparison.Ordinal))
            return "LAN direct" + value["局域网直连".Length..];
        if (value.StartsWith("中继连接 · 直连中断后已回退", StringComparison.Ordinal))
            return "Relayed · Fell back from direct" + value["中继连接 · 直连中断后已回退".Length..];
        if (value.StartsWith("中继连接 · 未收到 Agent 直连端点", StringComparison.Ordinal))
            return "Relayed · No direct endpoint" + value["中继连接 · 未收到 Agent 直连端点".Length..];
        if (value.StartsWith("中继连接 · ", StringComparison.Ordinal))
            return "Relayed · " + value["中继连接 · ".Length..];
        if (value.StartsWith("TCP 中继 · 正在连接 ", StringComparison.Ordinal))
            return "TCP relay · Connecting " + value["TCP 中继 · 正在连接 ".Length..];
        if (value.StartsWith("TCP 中继 · ", StringComparison.Ordinal))
            return "TCP relay · " + value["TCP 中继 · ".Length..];
        if (value.StartsWith("收到中继的桌面关闭通知", StringComparison.Ordinal))
            return "Remote desktop session closed by peer";
        return value;
    }

    /// <summary>按底层桌面状态代码和原始文案生成面向当前语言的显示文本。</summary>
    internal static string DesktopStateLabel(string? state, string? rawText)
    {
        if (!IsEnglish) return rawText ?? "";
        return state switch
        {
            "view" => "View-only mode",
            "control" => "Human control active",
            "pending" => "Switching to control…",
            "releasing" => "Returning to view-only…",
            "ended" => "Desktop session ended",
            _ => TranslateBackendText(rawText)
        };
    }
}
