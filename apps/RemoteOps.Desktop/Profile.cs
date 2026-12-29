using System.Text.Json;
using Avalonia;
using Avalonia.Controls;
using Avalonia.Layout;
using Avalonia.Media;

namespace RemoteOps.Desktop;

/// <summary>保存公开连接参数以及本机系统凭据库的引用。</summary>
internal sealed record Profile(string relay="", string server="", string ca="", string owner="", string? registration_key=null)
{
    private static string UserDirectory => Environment.GetEnvironmentVariable("REMOTEOPS_HUMAN_PROFILE_DIR") is { Length: > 0 } directory
        ? Path.GetFullPath(directory) : Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "RemoteOps");
    private static string UserPath => Path.Combine(UserDirectory, "human-desktop.json");
    internal bool IsConfigured => !string.IsNullOrEmpty(registration_key) ||
        (!string.IsNullOrEmpty(Environment.GetEnvironmentVariable("REMOTEOPS_HUMAN_CONTROLLER_TOKEN")) &&
         new[] { (relay, "REMOTEOPS_RELAY"), (server, "REMOTEOPS_SERVER_NAME"), (owner, "REMOTEOPS_CONTROLLER_OWNER_ID") }
            .All(setting => !string.IsNullOrWhiteSpace(setting.Item1) || !string.IsNullOrWhiteSpace(Environment.GetEnvironmentVariable(setting.Item2))));

    public static Profile Load()
    {
        foreach (var path in new[] { UserPath, Path.Combine(AppContext.BaseDirectory, "connection.json") })
            if (File.Exists(path)) return JsonSerializer.Deserialize<Profile>(File.ReadAllText(path)) ?? new();
        return new();
    }

    private static void Save(string path, string content)
    {
        var temp = path + "." + Guid.NewGuid().ToString("N");
        try {
            File.WriteAllText(temp, content);
            File.Move(temp, path, true);
        } finally { if (File.Exists(temp)) File.Delete(temp); }
    }

    internal static Profile Import(string code)
    {
        Directory.CreateDirectory(UserDirectory);
        // 同一用户的两个窗口不能并行覆盖系统凭据或当前配置。
        using var held = new FileStream(Path.Combine(UserDirectory, "human-import.lock"), FileMode.OpenOrCreate, FileAccess.Write, FileShare.None);
        var preview = DesktopCore.Enroll(code, false);
        if (Load().registration_key == preview.GetProperty("registration_key").GetString())
            throw new InvalidOperationException(DesktopStrings.T("这台电脑已经完成登记，可以直接重连。", "This computer is already enrolled and ready to reconnect."));
        var result = DesktopCore.Enroll(code, true);
        var key = result.GetProperty("registration_key").GetString()!;
        string ca = "";
        if (result.GetProperty("relay_ca_pem").GetString() is {} pem) {
            ca = Path.Combine(UserDirectory, "human-" + key + ".pem");
            Save(ca, pem);
        }
        var profile = new Profile(result.GetProperty("relay").GetString()!, result.GetProperty("server").GetString()!,
            ca, result.GetProperty("owner").GetString()!, key);
        Save(UserPath, JsonSerializer.Serialize(profile));
        return profile;
    }

    public static Task<Profile?> Edit(Window parent)
    {
        var dialog = new Window { Title=DesktopStrings.T("导入人工运维授权串", "Import Operator Setup Code"), Width=560, MinWidth=420, MaxHeight=560, SizeToContent=SizeToContent.Height,
            WindowStartupLocation=WindowStartupLocation.CenterOwner };
        var panel = new StackPanel { Margin=new Thickness(24,20,24,16), Spacing=10 };
        panel.Children.Add(new TextBlock { Text=DesktopStrings.T("导入人工运维授权串", "Import Operator Setup Code"), FontSize=21, FontWeight=FontWeight.SemiBold });
        panel.Children.Add(new TextBlock { Text=DesktopStrings.T("粘贴管理员在中继后台为这台电脑生成的授权串。", "Paste the setup code issued from the Relay Admin console for this computer."), TextWrapping=TextWrapping.Wrap });
        var input = new TextBox {
            Watermark=DesktopStrings.T("粘贴人工运维授权串", "Paste operator setup code"), PasswordChar='●', MaxLength=131072,
            AcceptsReturn=true, TextWrapping=TextWrapping.Wrap, Height=104,
            VerticalContentAlignment=VerticalAlignment.Top
        };
        ScrollViewer.SetHorizontalScrollBarVisibility(input, Avalonia.Controls.Primitives.ScrollBarVisibility.Disabled);
        ScrollViewer.SetVerticalScrollBarVisibility(input, Avalonia.Controls.Primitives.ScrollBarVisibility.Auto);
        Avalonia.Automation.AutomationProperties.SetName(input, DesktopStrings.T("人工运维授权串", "Operator setup code"));
        panel.Children.Add(input);
        var reveal = new CheckBox { Content=DesktopStrings.T("显示授权串", "Show setup code") };
        reveal.IsCheckedChanged += (_,_) => input.RevealPassword = reveal.IsChecked == true;
        panel.Children.Add(reveal);
        var feedback = new TextBlock { TextWrapping=TextWrapping.Wrap, IsVisible=false };
        void SetFeedback(string text)
        {
            feedback.Text=text;
            feedback.IsVisible=!string.IsNullOrEmpty(text);
        }
        panel.Children.Add(feedback);
        var actions = new StackPanel { Orientation=Orientation.Horizontal, Spacing=10 };
        var cancel = new Button { Content=DesktopStrings.T("取消", "Cancel") };
        var submit = new Button { Content=DesktopStrings.T("查看接入地址", "Inspect endpoint"), Classes={ "primary" }, IsEnabled=false };
        actions.Children.Add(cancel);
        actions.Children.Add(submit);
        panel.Children.Add(actions);
        bool previewed=false, importing=false;
        input.TextChanged += (_,_) => {
            previewed=false; SetFeedback(""); submit.Content=DesktopStrings.T("查看接入地址", "Inspect endpoint");
            submit.IsEnabled=!string.IsNullOrWhiteSpace(input.Text);
        };
        cancel.Click += (_,_) => dialog.Close(null);
        dialog.Closing += (_,e) => { if (importing) e.Cancel=true; };
        submit.Click += async (_,_) => {
            var code=(input.Text ?? "").ReplaceLineEndings("").Trim();
            try {
                if (!previewed) {
                    var info=DesktopCore.Enroll(code, false);
                    SetFeedback(DesktopStrings.T(
                        $"登记服务　{info.GetProperty("enrollment_url").GetString()}\n运维中继　{info.GetProperty("relay").GetString()}",
                        $"Enrollment: {info.GetProperty("enrollment_url").GetString()}\nRelay: {info.GetProperty("relay").GetString()}"));
                    previewed=true; submit.Content=DesktopStrings.T("确认导入并连接", "Confirm & Connect");
                    return;
                }
                importing=true; reveal.IsChecked=false;
                reveal.IsEnabled=input.IsEnabled=cancel.IsEnabled=submit.IsEnabled=false;
                SetFeedback(DesktopStrings.T("正在登记这台电脑…", "Enrolling this computer…"));
                var profile=await Task.Run(() => Import(code));
                importing=false; input.Clear(); dialog.Close(profile);
            } catch(Exception error) {
                importing=false; reveal.IsEnabled=input.IsEnabled=cancel.IsEnabled=submit.IsEnabled=true;
                SetFeedback(error.Message);
            }
        };
        dialog.Closed += (_,_) => { reveal.IsChecked=false; input.Clear(); };
        dialog.Content=new ScrollViewer { Content=panel, HorizontalScrollBarVisibility=Avalonia.Controls.Primitives.ScrollBarVisibility.Disabled };
        dialog.Opened += (_,_) => input.Focus();
        return dialog.ShowDialog<Profile?>(parent);
    }
}
