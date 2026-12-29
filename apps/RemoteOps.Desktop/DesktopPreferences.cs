using System.Text.Json;
using Avalonia;
using Avalonia.Controls;
using Avalonia.Automation;
using Avalonia.Styling;

namespace RemoteOps.Desktop;

// 保存本机的界面偏好，与连接参数及凭据独立。
internal sealed record DesktopPreferences(
    string Theme = "auto",
    HashSet<string>? ClipboardOff = null,
    bool? MacCommandAsCtrl = null,
    string? Language = null)
{
    // 窗口冒烟测试可为当前进程指定独立的偏好文件。
    internal static readonly string FilePath = AppContext.GetData("RemoteOps.Desktop.AppearancePath") as string
        ?? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "RemoteOps", "appearance.json");

    internal static DesktopPreferences Load()
    {
        try
        {
            return JsonSerializer.Deserialize<DesktopPreferences>(File.ReadAllText(FilePath)) ?? new();
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException or JsonException)
        {
            return new();
        }
    }

    internal static void Change(Func<DesktopPreferences, DesktopPreferences> update)
    {
        if (OperatingSystem.IsWindows())
        {
            using var guard = new Mutex(false, "RemoteOps.HumanDesktop.Preferences");
            try { if (!guard.WaitOne(TimeSpan.FromSeconds(2))) throw new IOException("本机设置正在保存，请重试"); }
            catch (AbandonedMutexException) { }
            try { WriteUpdated(update); }
            finally { guard.ReleaseMutex(); }
            return;
        }

        Directory.CreateDirectory(Path.GetDirectoryName(FilePath)!);
        var lockPath = FilePath + ".lock";
        var deadline = Environment.TickCount64 + 2000;
        FileStream? fileLock = null;
        while (fileLock == null)
        {
            try
            {
                fileLock = new FileStream(lockPath, FileMode.OpenOrCreate, FileAccess.Write, FileShare.None);
            }
            catch (IOException) when (Environment.TickCount64 < deadline)
            {
                Thread.Sleep(20);
            }
        }
        using (fileLock)
        {
            WriteUpdated(update);
        }
    }

    private static void WriteUpdated(Func<DesktopPreferences, DesktopPreferences> update)
    {
        var temp = FilePath + "." + Guid.NewGuid().ToString("N");
        try
        {
            var next = update(Load());
            Directory.CreateDirectory(Path.GetDirectoryName(FilePath)!);
            File.WriteAllText(temp, JsonSerializer.Serialize(next));
            File.Move(temp, FilePath, true);
            Apply(next.Theme);
        }
        finally
        {
            if (File.Exists(temp)) File.Delete(temp);
        }
    }

    internal static void Apply(string? choice)
    {
        if (Application.Current is {} app)
            app.RequestedThemeVariant = choice switch
            {
                "light" => ThemeVariant.Light,
                "dark" => ThemeVariant.Dark,
                _ => ThemeVariant.Default
            };
    }

    internal static string RequestedTheme => Application.Current?.RequestedThemeVariant switch
    {
        var theme when theme == ThemeVariant.Light => "light",
        var theme when theme == ThemeVariant.Dark => "dark",
        _ => "auto"
    };

    internal static bool SetTheme(string theme)
    {
        try
        {
            Change(preferences => preferences with { Theme = theme });
            return true;
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException)
        {
            Apply(theme);
            return false;
        }
    }

    internal static bool ClipboardEnabled(string device) => !(Load().ClipboardOff?.Contains(device) ?? false);

    internal static void SaveClipboard(string device, bool enabled) => Change(current =>
    {
        var off = new HashSet<string>(current.ClipboardOff ?? []);
        if (enabled) off.Remove(device); else off.Add(device);
        return current with { ClipboardOff = off };
    });

    internal static bool MacCommandAsCtrlEnabled() => Load().MacCommandAsCtrl ?? true;

    internal static void SaveMacCommandAsCtrl(bool enabled) =>
        Change(current => current with { MacCommandAsCtrl = enabled });

    internal static bool SetLanguage(string language)
    {
        var normalized = DesktopStrings.Normalize(language) ?? DesktopStrings.Current;
        try
        {
            Change(preferences => preferences with { Language = normalized });
            DesktopStrings.Apply(normalized);
            return true;
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException)
        {
            DesktopStrings.Apply(normalized);
            return false;
        }
    }
}

/// <summary>从任意控制端窗口设置全应用的外观。</summary>
public sealed class AppearanceButton : Button
{
    private readonly Dictionary<string, MenuItem> choices = new();

    /// <inheritdoc/>
    protected override Type StyleKeyOverride => typeof(Button);

    /// <summary>创建三种主题选择。</summary>
    public AppearanceButton()
    {
        var menu = new MenuFlyout();
        foreach (var id in new[] { "auto", "light", "dark" })
        {
            var item = new MenuItem { ToggleType = MenuItemToggleType.Radio };
            item.Click += (_, _) =>
            {
                var saved = DesktopPreferences.SetTheme(id);
                ToolTip.SetTip(this, saved
                    ? DesktopStrings.T("选择自动、浅色或深色外观", "Choose Auto, Light, or Dark theme")
                    : DesktopStrings.T("本次已切换，偏好写入失败", "Applied for this session; failed to save preference"));
            };
            choices.Add(id, item);
            menu.Items.Add(item);
        }
        menu.Opening += (_, _) =>
        {
            var selected = DesktopPreferences.RequestedTheme;
            foreach (var (id, item) in choices) item.IsChecked = id == selected;
        };
        Flyout = menu;
        ApplyLocalization();
        DesktopStrings.Changed += ApplyLocalization;
        DetachedFromVisualTree += (_, _) => DesktopStrings.Changed -= ApplyLocalization;
    }

    internal void ApplyLocalization()
    {
        Content = DesktopStrings.T("外观", "Theme");
        AutomationProperties.SetName(this, DesktopStrings.T("外观主题", "Appearance theme"));
        ToolTip.SetTip(this, DesktopStrings.T("选择自动、浅色或深色外观", "Choose Auto, Light, or Dark theme"));
        choices["auto"].Header = DesktopStrings.T("自动（跟随系统）", "Auto (System)");
        choices["light"].Header = DesktopStrings.T("浅色", "Light");
        choices["dark"].Header = DesktopStrings.T("深色", "Dark");
    }
}
