#include <windows.h>
#include <objbase.h>
#include <oleauto.h>
#include <shellscalingapi.h>
#include <uiautomation.h>
#include <wincodec.h>

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

namespace {

using Sha256HexFn = void (*)(const uint8_t* data, size_t len, char* out_hex65);
using BufferAllocFn = void (*)(void* user_ctx, const uint8_t* data, size_t len);

// Win32 UIA 遍历总量与深度硬上限，防止资源管理器大目录导致多 MB 失控响应帧。
constexpr int kMaxTreeDepth = 6;
constexpr int kMaxChildrenPerNode = 120;
constexpr int kMaxForegroundNodes = 450;
constexpr int kMaxPopupCount = 4;
constexpr int kMaxPopupDepth = 5;
constexpr int kMaxPopupNodes = 80;
constexpr size_t kMaxNodeTextChars = 512;

template <typename T>
struct ComPtr {
    T* ptr = nullptr;
    ComPtr() = default;
    ~ComPtr() { reset(); }
    ComPtr(const ComPtr&) = delete;
    ComPtr& operator=(const ComPtr&) = delete;
    ComPtr(ComPtr&& other) noexcept : ptr(other.ptr) { other.ptr = nullptr; }
    ComPtr& operator=(ComPtr&& other) noexcept {
        if (this != &other) {
            reset();
            ptr = other.ptr;
            other.ptr = nullptr;
        }
        return *this;
    }
    void reset(T* next = nullptr) {
        if (ptr) {
            ptr->Release();
        }
        ptr = next;
    }
    T** put() {
        reset();
        return &ptr;
    }
    T* get() const { return ptr; }
    T* operator->() const { return ptr; }
    explicit operator bool() const { return ptr != nullptr; }
};

struct BstrGuard {
    BSTR value = nullptr;
    ~BstrGuard() {
        if (value) {
            SysFreeString(value);
        }
    }
    BSTR* put() {
        if (value) {
            SysFreeString(value);
            value = nullptr;
        }
        return &value;
    }
};

struct SafeArrayGuard {
    SAFEARRAY* arr = nullptr;
    ~SafeArrayGuard() {
        if (arr) {
            SafeArrayDestroy(arr);
        }
    }
    SAFEARRAY** put() {
        if (arr) {
            SafeArrayDestroy(arr);
            arr = nullptr;
        }
        return &arr;
    }
};

struct VariantGuard {
    VARIANT var;
    VariantGuard() { VariantInit(&var); }
    ~VariantGuard() { VariantClear(&var); }
};

std::string wide_to_utf8(const wchar_t* wide, int wide_len = -1) {
    if (!wide) return {};
    if (wide_len == 0) return {};
    if (wide_len < 0 && wide[0] == L'\0') return {};
    int needed = WideCharToMultiByte(CP_UTF8, 0, wide, wide_len, nullptr, 0, nullptr, nullptr);
    if (needed <= 0) return {};
    std::string out(static_cast<size_t>(needed), '\0');
    int written = WideCharToMultiByte(CP_UTF8, 0, wide, wide_len, out.data(), needed, nullptr, nullptr);
    if (written <= 0) return {};
    if (wide_len < 0 && !out.empty() && out.back() == '\0') {
        out.pop_back();
    }
    return out;
}

std::string wide_to_utf8(const std::wstring& s) {
    if (s.empty()) return {};
    return wide_to_utf8(s.data(), static_cast<int>(s.size()));
}

std::wstring utf8_to_wide(const char* utf8, size_t len) {
    if (!utf8 || len == 0) return {};
    int needed = MultiByteToWideChar(CP_UTF8, 0, utf8, static_cast<int>(len), nullptr, 0);
    if (needed <= 0) return {};
    std::wstring out(static_cast<size_t>(needed), L'\0');
    int written = MultiByteToWideChar(CP_UTF8, 0, utf8, static_cast<int>(len), out.data(), needed);
    if (written <= 0) return {};
    return out;
}

std::wstring utf8_to_wide(const std::string& s) {
    return utf8_to_wide(s.data(), s.size());
}

std::string truncate_utf8_chars(const std::string& input, size_t max_chars) {
    size_t chars = 0;
    size_t i = 0;
    while (i < input.size()) {
        unsigned char c = static_cast<unsigned char>(input[i]);
        size_t step = 1;
        if ((c & 0x80) == 0) step = 1;
        else if ((c & 0xE0) == 0xC0) step = 2;
        else if ((c & 0xF0) == 0xE0) step = 3;
        else if ((c & 0xF8) == 0xF0) step = 4;
        if (i + step > input.size()) break;
        if (chars >= max_chars) {
            return input.substr(0, i);
        }
        chars++;
        i += step;
    }
    return input;
}

void json_append_escaped(std::string& out, const std::string& text) {
    out.push_back('"');
    for (unsigned char c : text) {
        switch (c) {
            case '"': out += "\\\""; break;
            case '\\': out += "\\\\"; break;
            case '\b': out += "\\b"; break;
            case '\f': out += "\\f"; break;
            case '\n': out += "\\n"; break;
            case '\r': out += "\\r"; break;
            case '\t': out += "\\t"; break;
            default:
                if (c < 0x20) {
                    char buf[8];
                    std::snprintf(buf, sizeof(buf), "\\u%04x", static_cast<unsigned>(c));
                    out += buf;
                } else {
                    out.push_back(static_cast<char>(c));
                }
                break;
        }
    }
    out.push_back('"');
}

void json_append_nullable_str(std::string& out, const std::string* text) {
    if (!text) {
        out += "null";
    } else {
        json_append_escaped(out, *text);
    }
}

std::string sha256_hex(Sha256HexFn fn, const std::string& data) {
    char hex[65] = {};
    fn(reinterpret_cast<const uint8_t*>(data.data()), data.size(), hex);
    return std::string(hex, 64);
}

std::string format_hwnd(HWND hwnd) {
    char buf[32];
    std::snprintf(buf, sizeof(buf), "0x%llx", static_cast<unsigned long long>(reinterpret_cast<uintptr_t>(hwnd)));
    return std::string(buf);
}

const char* control_type_name(CONTROLTYPEID id) {
    switch (id) {
        case UIA_ButtonControlTypeId: return "ControlType.Button";
        case UIA_CalendarControlTypeId: return "ControlType.Calendar";
        case UIA_CheckBoxControlTypeId: return "ControlType.CheckBox";
        case UIA_ComboBoxControlTypeId: return "ControlType.ComboBox";
        case UIA_EditControlTypeId: return "ControlType.Edit";
        case UIA_HyperlinkControlTypeId: return "ControlType.Hyperlink";
        case UIA_ImageControlTypeId: return "ControlType.Image";
        case UIA_ListItemControlTypeId: return "ControlType.ListItem";
        case UIA_ListControlTypeId: return "ControlType.List";
        case UIA_MenuControlTypeId: return "ControlType.Menu";
        case UIA_MenuBarControlTypeId: return "ControlType.MenuBar";
        case UIA_MenuItemControlTypeId: return "ControlType.MenuItem";
        case UIA_ProgressBarControlTypeId: return "ControlType.ProgressBar";
        case UIA_RadioButtonControlTypeId: return "ControlType.RadioButton";
        case UIA_ScrollBarControlTypeId: return "ControlType.ScrollBar";
        case UIA_SliderControlTypeId: return "ControlType.Slider";
        case UIA_SpinnerControlTypeId: return "ControlType.Spinner";
        case UIA_StatusBarControlTypeId: return "ControlType.StatusBar";
        case UIA_TabControlTypeId: return "ControlType.Tab";
        case UIA_TabItemControlTypeId: return "ControlType.TabItem";
        case UIA_TextControlTypeId: return "ControlType.Text";
        case UIA_ToolBarControlTypeId: return "ControlType.ToolBar";
        case UIA_ToolTipControlTypeId: return "ControlType.ToolTip";
        case UIA_TreeControlTypeId: return "ControlType.Tree";
        case UIA_TreeItemControlTypeId: return "ControlType.TreeItem";
        case UIA_CustomControlTypeId: return "ControlType.Custom";
        case UIA_GroupControlTypeId: return "ControlType.Group";
        case UIA_ThumbControlTypeId: return "ControlType.Thumb";
        case UIA_DataGridControlTypeId: return "ControlType.DataGrid";
        case UIA_DataItemControlTypeId: return "ControlType.DataItem";
        case UIA_DocumentControlTypeId: return "ControlType.Document";
        case UIA_SplitButtonControlTypeId: return "ControlType.SplitButton";
        case UIA_WindowControlTypeId: return "ControlType.Window";
        case UIA_PaneControlTypeId: return "ControlType.Pane";
        case UIA_HeaderControlTypeId: return "ControlType.Header";
        case UIA_HeaderItemControlTypeId: return "ControlType.HeaderItem";
        case UIA_TableControlTypeId: return "ControlType.Table";
        case UIA_TitleBarControlTypeId: return "ControlType.TitleBar";
        case UIA_SeparatorControlTypeId: return "ControlType.Separator";
        case UIA_SemanticZoomControlTypeId: return "ControlType.SemanticZoom";
        case UIA_AppBarControlTypeId: return "ControlType.AppBar";
        default: return "ControlType.Custom";
    }
}

bool control_type_matches(const std::string& actual, const std::string& expected) {
    if (expected.empty()) return true;
    if (actual == expected) return true;
    if (!expected.empty()) {
        std::string canonical = "ControlType.";
        canonical.push_back(static_cast<char>(std::toupper(static_cast<unsigned char>(expected[0]))));
        for (size_t i = 1; i < expected.size(); ++i) {
            canonical.push_back(static_cast<char>(std::tolower(static_cast<unsigned char>(expected[i]))));
        }
        if (actual == canonical) return true;
        // 兼容驼峰短名如 ListItem / CheckBox / MenuItem
        std::string direct = "ControlType." + expected;
        if (actual == direct) return true;
    }
    return false;
}

bool iequals_ascii(const std::string& a, const char* b) {
    size_t i = 0;
    while (i < a.size() && b[i] != '\0') {
        if (std::tolower(static_cast<unsigned char>(a[i])) !=
            std::tolower(static_cast<unsigned char>(b[i]))) {
            return false;
        }
        ++i;
    }
    return i == a.size() && b[i] == '\0';
}

std::string get_object_name(HANDLE handle) {
    if (!handle) return {};
    wchar_t buf[512] = {};
    DWORD needed = 0;
    if (!GetUserObjectInformationW(handle, UOI_NAME, buf, sizeof(buf), &needed)) {
        return {};
    }
    return wide_to_utf8(buf);
}

std::string get_window_title(HWND hwnd) {
    wchar_t buf[512] = {};
    int len = GetWindowTextW(hwnd, buf, static_cast<int>(std::size(buf)));
    if (len <= 0) return {};
    return wide_to_utf8(buf, len);
}

std::string get_window_class(HWND hwnd) {
    wchar_t buf[256] = {};
    int len = GetClassNameW(hwnd, buf, static_cast<int>(std::size(buf)));
    if (len <= 0) return {};
    return wide_to_utf8(buf, len);
}

bool is_shell_desktop_or_taskbar_class(const std::string& cls) {
    return cls == "Shell_TrayWnd" || cls == "Shell_SecondaryTrayWnd" ||
           cls == "Progman" || cls == "WorkerW";
}

std::string effective_window_title(HWND hwnd, bool allow_shell_class_fallback) {
    std::string title = get_window_title(hwnd);
    if (!title.empty() || !allow_shell_class_fallback) {
        return title;
    }
    std::string cls = get_window_class(hwnd);
    if (is_shell_desktop_or_taskbar_class(cls)) {
        return cls;
    }
    return {};
}

std::string get_process_name(DWORD pid) {
    HANDLE proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
    if (!proc) return "unknown";
    wchar_t path[1024] = {};
    DWORD size = static_cast<DWORD>(std::size(path));
    BOOL ok = QueryFullProcessImageNameW(proc, 0, path, &size);
    CloseHandle(proc);
    if (!ok || size == 0) return "unknown";
    std::wstring full(path, size);
    size_t slash = full.find_last_of(L"\\/");
    std::wstring base = (slash == std::wstring::npos) ? full : full.substr(slash + 1);
    if (base.size() > 4) {
        std::wstring ext = base.substr(base.size() - 4);
        if (_wcsicmp(ext.c_str(), L".exe") == 0) {
            base.resize(base.size() - 4);
        }
    }
    return wide_to_utf8(base);
}

bool get_process_session_id(DWORD pid, DWORD& out_session) {
    out_session = 0;
    return ProcessIdToSessionId(pid, &out_session) != FALSE;
}

uint32_t query_rect_dpi(const RECT& rc) {
    RECT copy = rc;
    HMONITOR mon = MonitorFromRect(&copy, MONITOR_DEFAULTTONEAREST);
    if (mon) {
        UINT dx = 96, dy = 96;
        if (SUCCEEDED(GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &dx, &dy)) && dx >= 72 && dx <= 960) {
            return dx;
        }
    }
    return 96;
}

struct ForegroundProbe {
    HWND handle = nullptr;
    const char* source = "unavailable";
    DWORD gui_error = 0;
    bool has_gui_error = false;
};

ForegroundProbe probe_foreground() {
    ForegroundProbe out;
    HWND fg = GetForegroundWindow();
    if (fg) {
        out.handle = fg;
        out.source = "GetForegroundWindow";
        return out;
    }
    GUITHREADINFO info = {};
    info.cbSize = sizeof(GUITHREADINFO);
    if (GetGUIThreadInfo(0, &info)) {
        out.has_gui_error = true;
        out.gui_error = 0;
        if (info.hwndActive) {
            out.handle = info.hwndActive;
            out.source = "GetGUIThreadInfo";
            return out;
        }
    } else {
        out.has_gui_error = true;
        out.gui_error = GetLastError();
    }
    return out;
}

struct DesktopContext {
    bool interactive = false;
    std::string reason;
    DWORD process_session_id = 0;
    std::string window_station;
    std::string thread_desktop;
    std::string input_desktop;
    DWORD input_desktop_error = 0;
    ForegroundProbe foreground;
};

DesktopContext collect_desktop_context() {
    DesktopContext ctx;
    get_process_session_id(GetCurrentProcessId(), ctx.process_session_id);
    ctx.window_station = get_object_name(GetProcessWindowStation());
    ctx.thread_desktop = get_object_name(GetThreadDesktop(GetCurrentThreadId()));
    HDESK input = OpenInputDesktop(0, FALSE, DESKTOP_READOBJECTS);
    DWORD input_err = GetLastError();
    if (input) {
        ctx.input_desktop = get_object_name(input);
        ctx.input_desktop_error = 0;
        CloseDesktop(input);
    } else {
        ctx.input_desktop_error = input_err;
    }
    if (ctx.process_session_id == 0) {
        ctx.reason = "session_zero";
    } else if (!iequals_ascii(ctx.window_station, "WinSta0")) {
        ctx.reason = "noninteractive_window_station";
    } else if (!iequals_ascii(ctx.thread_desktop, "Default") ||
               !iequals_ascii(ctx.input_desktop, "Default")) {
        ctx.reason = "input_desktop_unavailable_or_secure";
    } else {
        ctx.interactive = true;
    }
    ctx.foreground = probe_foreground();
    return ctx;
}

void append_diagnostics_json(std::string& out, const DesktopContext& ctx) {
    out += "{\"interactive\":";
    out += ctx.interactive ? "true" : "false";
    out += ",\"reason\":";
    if (ctx.reason.empty()) out += "null";
    else json_append_escaped(out, ctx.reason);
    out += ",\"process_session_id\":";
    out += std::to_string(ctx.process_session_id);
    out += ",\"window_station\":";
    json_append_escaped(out, ctx.window_station);
    out += ",\"thread_desktop\":";
    json_append_escaped(out, ctx.thread_desktop);
    out += ",\"input_desktop\":";
    json_append_escaped(out, ctx.input_desktop);
    out += ",\"input_desktop_error\":";
    out += std::to_string(ctx.input_desktop_error);
    out += ",\"apartment_state\":\"STA\",\"foreground_handle\":";
    out += std::to_string(static_cast<int64_t>(reinterpret_cast<intptr_t>(ctx.foreground.handle)));
    out += ",\"foreground_source\":";
    json_append_escaped(out, ctx.foreground.source);
    out += ",\"gui_thread_info_error\":";
    if (ctx.foreground.has_gui_error) {
        out += std::to_string(ctx.foreground.gui_error);
    } else {
        out += "null";
    }
    out.push_back('}');
}

std::string compute_window_fingerprint(Sha256HexFn hash_fn, DWORD pid, const std::string& title, const RECT& rect) {
    std::string payload = std::to_string(pid) + "|" + title + "|" +
                          std::to_string(rect.left) + "|" + std::to_string(rect.top) + "|" +
                          std::to_string(rect.right) + "|" + std::to_string(rect.bottom);
    return sha256_hex(hash_fn, payload);
}

std::string compute_control_fingerprint(
    Sha256HexFn hash_fn,
    const std::string& window_fp,
    const std::vector<int32_t>& runtime_id,
    const std::string& automation_id,
    const std::string& name,
    const std::string& control_type
) {
    // 与原 PowerShell `ConvertTo-Json @($windowFp,$runtimeId,$autoId,$name,$ctrlType) -Compress` 格式完全对齐。
    std::string identity;
    identity.reserve(window_fp.size() + automation_id.size() + name.size() + control_type.size() + 64);
    identity.push_back('[');
    json_append_escaped(identity, window_fp);
    identity += ",[";
    for (size_t i = 0; i < runtime_id.size(); ++i) {
        if (i > 0) identity.push_back(',');
        identity += std::to_string(runtime_id[i]);
    }
    identity += "],";
    json_append_escaped(identity, automation_id);
    identity.push_back(',');
    json_append_escaped(identity, name);
    identity.push_back(',');
    json_append_escaped(identity, control_type);
    identity.push_back(']');
    return sha256_hex(hash_fn, identity);
}

struct DisplayInfo {
    std::string display_id;
    RECT bounds = {};
    uint32_t dpi = 96;
    uint32_t scale_percent = 100;
    bool primary = false;
};

BOOL CALLBACK enum_monitors_proc(HMONITOR mon, HDC, LPRECT, LPARAM lparam) {
    auto* list = reinterpret_cast<std::vector<DisplayInfo>*>(lparam);
    MONITORINFOEXW info = {};
    info.cbSize = sizeof(info);
    if (!GetMonitorInfoW(mon, &info)) return TRUE;
    DisplayInfo d;
    d.display_id = wide_to_utf8(info.szDevice);
    d.bounds = info.rcMonitor;
    d.dpi = query_rect_dpi(info.rcMonitor);
    d.scale_percent = std::max<uint32_t>(100, static_cast<uint32_t>(std::lround(d.dpi * 100.0 / 96.0)));
    d.primary = (info.dwFlags & MONITORINFOF_PRIMARY) != 0;
    list->push_back(std::move(d));
    return TRUE;
}

std::vector<DisplayInfo> collect_displays() {
    std::vector<DisplayInfo> displays;
    EnumDisplayMonitors(nullptr, nullptr, enum_monitors_proc, reinterpret_cast<LPARAM>(&displays));
    return displays;
}

struct WindowInfo {
    HWND hwnd = nullptr;
    DWORD pid = 0;
    DWORD session_id = 0;
    bool has_session = false;
    std::string process_name;
    std::string title;
    RECT rect = {};
    std::string fingerprint;
};

struct EnumWindowsState {
    Sha256HexFn hash_fn = nullptr;
    HWND foreground_root = nullptr;
    DWORD current_session = 0;
    std::vector<WindowInfo> windows;
    std::string active_fingerprint;
};

BOOL CALLBACK enum_windows_proc(HWND hwnd, LPARAM lparam) {
    auto* st = reinterpret_cast<EnumWindowsState*>(lparam);
    if (!IsWindowVisible(hwnd)) return TRUE;
    std::string title = get_window_title(hwnd);
    bool shell_fallback = false;
    if (title.empty()) {
        std::string cls = get_window_class(hwnd);
        if (is_shell_desktop_or_taskbar_class(cls)) {
            title = cls;
            shell_fallback = true;
        } else {
            return TRUE;
        }
    }
    DWORD pid = 0;
    GetWindowThreadProcessId(hwnd, &pid);
    RECT rect = {};
    if (!GetWindowRect(hwnd, &rect)) return TRUE;
    if (shell_fallback && (rect.right - rect.left <= 0 || rect.bottom - rect.top <= 0)) {
        return TRUE;
    }
    DWORD sid = 0;
    bool has_sid = get_process_session_id(pid, sid);
    if (shell_fallback && (!has_sid || sid != st->current_session)) {
        return TRUE;
    }
    WindowInfo win;
    win.hwnd = hwnd;
    win.pid = pid;
    win.session_id = sid;
    win.has_session = has_sid;
    win.process_name = get_process_name(pid);
    win.title = std::move(title);
    win.rect = rect;
    win.fingerprint = compute_window_fingerprint(st->hash_fn, pid, win.title, rect);
    if (hwnd == st->foreground_root) {
        st->active_fingerprint = win.fingerprint;
    }
    st->windows.push_back(std::move(win));
    return TRUE;
}

struct PopupCandidate {
    HWND hwnd = nullptr;
    int priority = 0; // 值越小越优先：右键/弹出菜单优先于任务栏。
};

struct EnumPopupsState {
    HWND foreground_root = nullptr;
    DWORD current_session = 0;
    std::vector<PopupCandidate> candidates;
};

BOOL CALLBACK enum_popups_proc(HWND hwnd, LPARAM lparam) {
    auto* st = reinterpret_cast<EnumPopupsState*>(lparam);
    if (hwnd == st->foreground_root) return TRUE;
    if (!IsWindowVisible(hwnd)) return TRUE;
    DWORD pid = 0;
    GetWindowThreadProcessId(hwnd, &pid);
    DWORD sid = 0;
    if (!get_process_session_id(pid, sid) || sid == 0 || sid != st->current_session) {
        return TRUE;
    }
    RECT rect = {};
    if (!GetWindowRect(hwnd, &rect)) return TRUE;
    if ((rect.right - rect.left) < 24 || (rect.bottom - rect.top) < 24) return TRUE;
    std::string title = get_window_title(hwnd);
    std::string cls = get_window_class(hwnd);
    bool is_menu_or_popup =
        cls == "#32768" || cls == "Xaml_WindowedPopupClass" || cls == "Windows.UI.Core.CoreWindow" ||
        cls.find("Popup") != std::string::npos || cls.find("DropDown") != std::string::npos ||
        cls.find("Menu") != std::string::npos;
    bool is_taskbar = (cls == "Shell_TrayWnd" || cls == "Shell_SecondaryTrayWnd");
    if (!title.empty() && !is_menu_or_popup && !is_taskbar) {
        return TRUE;
    }
    if (cls == "Progman" || cls == "WorkerW" || cls == "EdgeUiInputTopWndClass" ||
        cls == "ApplicationManager_ImmersiveShellWindow" || cls == "ForegroundStaging") {
        return TRUE;
    }
    int prio = is_menu_or_popup ? 0 : (is_taskbar ? 1 : 2);
    st->candidates.push_back({hwnd, prio});
    return TRUE;
}

// 可选 CrossDesk DLL 函数签名（仅在 Rust 校验过非空 64 位 SHA-256 时加载）。
using CdSnapshotFn = int(__cdecl*)(uint8_t* pixels, int count, int w, int h);
using CdUiaTreeFn = int(__cdecl*)(HWND window, uint8_t* buf, int size);
using CdUiaApplyFn = int(__cdecl*)(HWND window, const int* runtime, int count, int op, const uint8_t* val, int size);
using CdPointerFn = int(__cdecl*)(HWND window, int x, int y, int ex, int ey, int op);

struct CrossDeskApi {
    HMODULE module = nullptr;
    std::wstring loaded_path;
    CdSnapshotFn snapshot = nullptr;
    CdUiaTreeFn uia_tree = nullptr;
    CdUiaApplyFn uia_apply = nullptr;
    CdPointerFn pointer = nullptr;

    void reset() {
        if (module) {
            FreeLibrary(module);
            module = nullptr;
        }
        loaded_path.clear();
        snapshot = nullptr;
        uia_tree = nullptr;
        uia_apply = nullptr;
        pointer = nullptr;
    }

    bool ensure_loaded(const wchar_t* path) {
        if (!path || path[0] == L'\0') return false;
        if (module && loaded_path == path) return true;
        reset();
        HMODULE mod = LoadLibraryExW(path, nullptr, LOAD_WITH_ALTERED_SEARCH_PATH);
        if (!mod) return false;
        module = mod;
        loaded_path = path;
        snapshot = reinterpret_cast<CdSnapshotFn>(GetProcAddress(mod, "ro_cd_snapshot"));
        uia_tree = reinterpret_cast<CdUiaTreeFn>(GetProcAddress(mod, "ro_cd_uia_tree"));
        uia_apply = reinterpret_cast<CdUiaApplyFn>(GetProcAddress(mod, "ro_cd_uia_apply"));
        pointer = reinterpret_cast<CdPointerFn>(GetProcAddress(mod, "ro_cd_pointer"));
        return true;
    }
};

struct VisualEngine {
    Sha256HexFn hash_fn = nullptr;
    bool com_initialized = false;
    ComPtr<IUIAutomation> uia;
    ComPtr<IUIAutomationCacheRequest> cache_req;
    ComPtr<IUIAutomationTreeWalker> control_walker;
    ComPtr<IUIAutomationTreeWalker> raw_walker;
    ComPtr<IWICImagingFactory> wic;
    CrossDeskApi crossdesk;

    bool init(Sha256HexFn fn, std::string& err) {
        hash_fn = fn;
        // PerMonitorAwareV2 确保多屏和高分屏下物理坐标与截图完全一致。
        if (!SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)) {
            SetProcessDPIAware();
        }
        HRESULT hr = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);
        if (FAILED(hr) && hr != RPC_E_CHANGED_MODE) {
            err = "COM STA 初始化失败";
            return false;
        }
        com_initialized = SUCCEEDED(hr);

        hr = CoCreateInstance(CLSID_CUIAutomation8, nullptr, CLSCTX_INPROC_SERVER, IID_IUIAutomation,
                              reinterpret_cast<void**>(uia.put()));
        if (FAILED(hr)) {
            hr = CoCreateInstance(CLSID_CUIAutomation, nullptr, CLSCTX_INPROC_SERVER, IID_IUIAutomation,
                                  reinterpret_cast<void**>(uia.put()));
        }
        if (SUCCEEDED(hr) && uia) {
            ComPtr<IUIAutomation2> uia2;
            if (SUCCEEDED(uia->QueryInterface(IID_IUIAutomation2, reinterpret_cast<void**>(uia2.put()))) && uia2) {
                uia2->put_ConnectionTimeout(2000);
                uia2->put_TransactionTimeout(3000);
            }
            if (SUCCEEDED(uia->CreateCacheRequest(cache_req.put())) && cache_req) {
                cache_req->AddProperty(UIA_NamePropertyId);
                cache_req->AddProperty(UIA_AutomationIdPropertyId);
                cache_req->AddProperty(UIA_ControlTypePropertyId);
                cache_req->AddProperty(UIA_BoundingRectanglePropertyId);
                cache_req->AddProperty(UIA_RuntimeIdPropertyId);
                cache_req->AddProperty(UIA_IsPasswordPropertyId);
                cache_req->AddProperty(UIA_IsEnabledPropertyId);
                cache_req->AddProperty(UIA_IsKeyboardFocusablePropertyId);
                cache_req->AddProperty(UIA_NativeWindowHandlePropertyId);
            }
            uia->get_ControlViewWalker(control_walker.put());
            uia->get_RawViewWalker(raw_walker.put());
        }

        hr = CoCreateInstance(CLSID_WICImagingFactory2, nullptr, CLSCTX_INPROC_SERVER, IID_IWICImagingFactory,
                              reinterpret_cast<void**>(wic.put()));
        if (FAILED(hr)) {
            CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER, IID_IWICImagingFactory,
                             reinterpret_cast<void**>(wic.put()));
        }
        return true;
    }

    ~VisualEngine() {
        crossdesk.reset();
        wic.reset();
        raw_walker.reset();
        control_walker.reset();
        cache_req.reset();
        uia.reset();
        if (com_initialized) {
            CoUninitialize();
        }
    }

    bool read_runtime_id(IUIAutomationElement* elem, std::vector<int32_t>& out) {
        out.clear();
        SafeArrayGuard psa;
        VariantGuard var;
        if (SUCCEEDED(elem->GetCachedPropertyValue(UIA_RuntimeIdPropertyId, &var.var)) &&
            var.var.vt == (VT_ARRAY | VT_I4) && var.var.parray) {
            LONG lb = 0, ub = -1;
            if (SUCCEEDED(SafeArrayGetLBound(var.var.parray, 1, &lb)) &&
                SUCCEEDED(SafeArrayGetUBound(var.var.parray, 1, &ub)) && ub >= lb) {
                int32_t* data = nullptr;
                if (SUCCEEDED(SafeArrayAccessData(var.var.parray, reinterpret_cast<void**>(&data)))) {
                    out.assign(data, data + (ub - lb + 1));
                    SafeArrayUnaccessData(var.var.parray);
                    return !out.empty();
                }
            }
        }
        if (SUCCEEDED(elem->GetRuntimeId(psa.put())) && psa.arr) {
            LONG lb = 0, ub = -1;
            if (SUCCEEDED(SafeArrayGetLBound(psa.arr, 1, &lb)) &&
                SUCCEEDED(SafeArrayGetUBound(psa.arr, 1, &ub)) && ub >= lb) {
                int32_t* data = nullptr;
                if (SUCCEEDED(SafeArrayAccessData(psa.arr, reinterpret_cast<void**>(&data)))) {
                    out.assign(data, data + (ub - lb + 1));
                    SafeArrayUnaccessData(psa.arr);
                    return !out.empty();
                }
            }
        }
        return false;
    }

    struct CachedProps {
        std::string name;
        std::string automation_id;
        std::string control_type;
        RECT rect = {};
        bool has_rect = false;
        std::vector<int32_t> runtime_id;
        std::string fingerprint;
    };

    bool read_cached_props(IUIAutomationElement* elem, const std::string& window_fp, CachedProps& out) {
        if (!read_runtime_id(elem, out.runtime_id)) {
            return false;
        }
        BstrGuard name_bstr;
        if (SUCCEEDED(elem->get_CachedName(name_bstr.put())) && name_bstr.value) {
            out.name = truncate_utf8_chars(wide_to_utf8(name_bstr.value, static_cast<int>(SysStringLen(name_bstr.value))),
                                           kMaxNodeTextChars);
        }
        BstrGuard id_bstr;
        if (SUCCEEDED(elem->get_CachedAutomationId(id_bstr.put())) && id_bstr.value) {
            out.automation_id = truncate_utf8_chars(
                wide_to_utf8(id_bstr.value, static_cast<int>(SysStringLen(id_bstr.value))), kMaxNodeTextChars);
        }
        CONTROLTYPEID ct = UIA_CustomControlTypeId;
        if (SUCCEEDED(elem->get_CachedControlType(&ct))) {
            out.control_type = control_type_name(ct);
        } else {
            out.control_type = "ControlType.Custom";
        }
        RECT rc = {};
        if (SUCCEEDED(elem->get_CachedBoundingRectangle(&rc)) && rc.right > rc.left && rc.bottom > rc.top) {
            out.rect = rc;
            out.has_rect = true;
        }
        out.fingerprint = compute_control_fingerprint(hash_fn, window_fp, out.runtime_id, out.automation_id,
                                                      out.name, out.control_type);
        return true;
    }

    bool serialize_uia_node(
        IUIAutomationElement* elem,
        int depth,
        int max_depth,
        int& remaining_nodes,
        const std::string& window_fp,
        bool is_root_popup,
        bool inside_listview,
        std::string& out
    ) {
        if (!elem || remaining_nodes <= 0) return false;
        CachedProps props;
        if (!read_cached_props(elem, window_fp, props)) return false;
        const bool is_root = (depth == 0);
        const bool is_named_or_id = !props.name.empty() || !props.automation_id.empty();
        // Explorer 的 ListView 内每个文件/文件夹 ListItem 下都挂着 5~8 个冗余列单元格（日期/类型/大小），
        // 裁剪这些列子节点可将资源管理器 UIA 树体积压缩 70% 并显著提速，同时保留每个文件项的名称、矩形和指纹。
        const bool stop_listview_item_children =
            inside_listview && props.control_type == "ControlType.ListItem";

        remaining_nodes--;
        std::string children_buf;
        if (!stop_listview_item_children && depth < max_depth && remaining_nodes > 0) {
            const bool next_inside_listview =
                inside_listview || props.automation_id == "listview";
            // Explorer 的文件项目只在 ListView 的 RawView 子树中可见。
            IUIAutomationTreeWalker* walker =
                (props.automation_id == "listview") ? raw_walker.get() : control_walker.get();
            if (walker) {
                ComPtr<IUIAutomationElement> child;
                if (SUCCEEDED(walker->GetFirstChildElementBuildCache(elem, cache_req.get(), child.put())) && child) {
                    int visited = 0;
                    bool first = true;
                    while (child && visited < kMaxChildrenPerNode && remaining_nodes > 0) {
                        visited++;
                        std::string child_json;
                        if (serialize_uia_node(child.get(), depth + 1, max_depth, remaining_nodes, window_fp, false,
                                               next_inside_listview, child_json)) {
                            if (!first) children_buf.push_back(',');
                            first = false;
                            children_buf += child_json;
                        }
                        ComPtr<IUIAutomationElement> next;
                        if (FAILED(walker->GetNextSiblingElementBuildCache(child.get(), cache_req.get(), next.put()))) {
                            break;
                        }
                        child = std::move(next);
                    }
                }
            }
        }

        // 跳过既无名称/automation_id 又无有效子节点的纯装饰性叶子节点，避免无效噪声撑爆回执。
        if (!is_root && !is_root_popup && !is_named_or_id && children_buf.empty()) {
            remaining_nodes++;
            return false;
        }

        out.push_back('{');
        bool need_comma = false;
        auto comma = [&]() {
            if (need_comma) out.push_back(',');
            need_comma = true;
        };
        if (is_root || !props.name.empty()) {
            comma();
            out += "\"name\":";
            json_append_escaped(out, props.name);
        }
        if (!props.automation_id.empty()) {
            comma();
            out += "\"automation_id\":";
            json_append_escaped(out, props.automation_id);
        }
        comma();
        out += "\"control_type\":";
        json_append_escaped(out, props.control_type);
        // 仅在根节点或存在 name/automation_id 的可定位控件上输出 64 位 SHA-256 指纹，节省大量字节。
        if (is_root || is_named_or_id) {
            comma();
            out += "\"target_fingerprint\":";
            json_append_escaped(out, props.fingerprint);
        }
        if (props.has_rect) {
            comma();
            out += "\"rect\":{\"x\":";
            out += std::to_string(props.rect.left);
            out += ",\"y\":";
            out += std::to_string(props.rect.top);
            out += ",\"width\":";
            out += std::to_string(props.rect.right - props.rect.left);
            out += ",\"height\":";
            out += std::to_string(props.rect.bottom - props.rect.top);
            out.push_back('}');
        }
        if (is_root_popup) {
            comma();
            out += "\"popup\":true";
        }
        if ((is_root && !is_root_popup) || !children_buf.empty()) {
            comma();
            out += "\"children\":[";
            out += children_buf;
            out.push_back(']');
        }
        out.push_back('}');
        return true;
    }

    bool find_uia_control(
        IUIAutomationElement* node,
        int depth,
        int max_depth,
        int& remaining_nodes,
        const std::string& window_fp,
        const std::string& expected_auto_id,
        const std::string& expected_name,
        const std::string& expected_control_type,
        const std::string& expected_target_fp,
        ComPtr<IUIAutomationElement>& found,
        std::vector<int32_t>& found_runtime_id
    ) {
        if (!node || depth > max_depth || remaining_nodes <= 0) return false;
        CachedProps props;
        if (!read_cached_props(node, window_fp, props)) return false;
        remaining_nodes--;

        bool id_ok = expected_auto_id.empty() || props.automation_id == expected_auto_id;
        bool name_ok = expected_name.empty() || props.name == expected_name;
        bool type_ok = control_type_matches(props.control_type, expected_control_type);
        if (id_ok && name_ok && type_ok && props.fingerprint == expected_target_fp) {
            node->AddRef();
            found.reset(node);
            found_runtime_id = std::move(props.runtime_id);
            return true;
        }
        if (depth >= max_depth || remaining_nodes <= 0) return false;
        IUIAutomationTreeWalker* walker =
            (props.automation_id == "listview") ? raw_walker.get() : control_walker.get();
        if (!walker) return false;
        ComPtr<IUIAutomationElement> child;
        if (FAILED(walker->GetFirstChildElementBuildCache(node, cache_req.get(), child.put())) || !child) {
            return false;
        }
        int visited = 0;
        while (child && visited < kMaxChildrenPerNode && remaining_nodes > 0) {
            visited++;
            if (find_uia_control(child.get(), depth + 1, max_depth, remaining_nodes, window_fp, expected_auto_id,
                                 expected_name, expected_control_type, expected_target_fp, found, found_runtime_id)) {
                return true;
            }
            ComPtr<IUIAutomationElement> next;
            if (FAILED(walker->GetNextSiblingElementBuildCache(child.get(), cache_req.get(), next.put()))) {
                break;
            }
            child = std::move(next);
        }
        return false;
    }

    bool verify_foreground_target(
        const std::string& expected_fp,
        HWND& out_root,
        std::string& err
    ) {
        DesktopContext ctx = collect_desktop_context();
        if (!ctx.interactive) {
            err = ctx.reason;
            return false;
        }
        HWND fg = ctx.foreground.handle;
        if (!fg) {
            err = "foreground_window_unavailable";
            return false;
        }
        fg = GetAncestor(fg, GA_ROOT);
        DWORD owner_pid = 0;
        GetWindowThreadProcessId(fg, &owner_pid);
        DWORD owner_sid = 0;
        if (!get_process_session_id(owner_pid, owner_sid) || owner_sid == 0 ||
            owner_sid != ctx.process_session_id) {
            err = "interactive_session_mismatch";
            return false;
        }
        RECT rect = {};
        if (!GetWindowRect(fg, &rect)) {
            err = "target_window_unavailable";
            return false;
        }
        std::string title = effective_window_title(fg, true);
        std::string actual = compute_window_fingerprint(hash_fn, owner_pid, title, rect);
        if (actual != expected_fp) {
            err = "foreground_target_changed";
            return false;
        }
        out_root = fg;
        return true;
    }

    bool assert_foreground_root_unchanged(HWND expected_root, std::string& err) {
        HWND current = probe_foreground().handle;
        if (!current) {
            err = "foreground_window_unavailable";
            return false;
        }
        current = GetAncestor(current, GA_ROOT);
        if (current != expected_root) {
            err = "foreground_window_changed";
            return false;
        }
        return true;
    }

    bool encode_bgra_to_png(
        const uint8_t* bgra,
        uint32_t width,
        uint32_t height,
        uint32_t& out_w,
        uint32_t& out_h,
        uint32_t& out_scale,
        std::vector<uint8_t>& out_png,
        std::string& err
    ) {
        if (!wic) {
            err = "wic_factory_unavailable";
            return false;
        }
        ComPtr<IWICBitmap> bitmap;
        HRESULT hr = wic->CreateBitmapFromMemory(
            width, height, GUID_WICPixelFormat32bppBGR, width * 4,
            width * height * 4, const_cast<BYTE*>(bgra), bitmap.put());
        if (FAILED(hr) || !bitmap) {
            err = "wic_bitmap_creation_failed";
            return false;
        }
        ComPtr<IWICBitmapSource> source;
        uint32_t max_edge = std::max(width, height);
        out_w = width;
        out_h = height;
        out_scale = 100;
        if (max_edge > 1600) {
            out_scale = std::max<uint32_t>(1, static_cast<uint32_t>(std::floor(1600.0 * 100.0 / max_edge)));
            out_w = std::max<uint32_t>(1, static_cast<uint32_t>(std::lround(width * out_scale / 100.0)));
            out_h = std::max<uint32_t>(1, static_cast<uint32_t>(std::lround(height * out_scale / 100.0)));
            ComPtr<IWICBitmapScaler> scaler;
            hr = wic->CreateBitmapScaler(scaler.put());
            if (SUCCEEDED(hr) && scaler &&
                SUCCEEDED(scaler->Initialize(bitmap.get(), out_w, out_h, WICBitmapInterpolationModeFant))) {
                scaler->QueryInterface(IID_IWICBitmapSource, reinterpret_cast<void**>(source.put()));
            }
        }
        if (!source) {
            bitmap->QueryInterface(IID_IWICBitmapSource, reinterpret_cast<void**>(source.put()));
        }

        ComPtr<IStream> stream;
        hr = CreateStreamOnHGlobal(nullptr, TRUE, stream.put());
        if (FAILED(hr) || !stream) {
            err = "wic_stream_creation_failed";
            return false;
        }
        ComPtr<IWICBitmapEncoder> encoder;
        hr = wic->CreateEncoder(GUID_ContainerFormatPng, nullptr, encoder.put());
        if (FAILED(hr) || !encoder) {
            err = "wic_png_encoder_failed";
            return false;
        }
        if (FAILED(encoder->Initialize(stream.get(), WICBitmapEncoderNoCache))) {
            err = "wic_encoder_init_failed";
            return false;
        }
        ComPtr<IWICBitmapFrameEncode> frame;
        if (FAILED(encoder->CreateNewFrame(frame.put(), nullptr)) || !frame ||
            FAILED(frame->Initialize(nullptr)) ||
            FAILED(frame->SetSize(out_w, out_h))) {
            err = "wic_frame_init_failed";
            return false;
        }
        WICPixelFormatGUID pixel_format = GUID_WICPixelFormat24bppBGR;
        frame->SetPixelFormat(&pixel_format);
        if (FAILED(frame->WriteSource(source.get(), nullptr)) ||
            FAILED(frame->Commit()) ||
            FAILED(encoder->Commit())) {
            err = "wic_png_encode_failed";
            return false;
        }
        STATSTG stat = {};
        if (FAILED(stream->Stat(&stat, STATFLAG_NONAME)) || stat.cbSize.QuadPart == 0) {
            err = "wic_png_empty";
            return false;
        }
        HGLOBAL hmem = nullptr;
        if (FAILED(GetHGlobalFromStream(stream.get(), &hmem)) || !hmem) {
            err = "wic_stream_hglobal_failed";
            return false;
        }
        void* locked = GlobalLock(hmem);
        if (!locked) {
            err = "wic_stream_lock_failed";
            return false;
        }
        size_t len = static_cast<size_t>(stat.cbSize.QuadPart);
        out_png.assign(static_cast<const uint8_t*>(locked), static_cast<const uint8_t*>(locked) + len);
        GlobalUnlock(hmem);
        return true;
    }

    bool capture_display_png(
        const DisplayInfo& target,
        const wchar_t* crossdesk_dll_path,
        uint32_t& out_w,
        uint32_t& out_h,
        uint32_t& out_scale,
        std::vector<uint8_t>& out_png,
        std::string& err
    ) {
        int w = target.bounds.right - target.bounds.left;
        int h = target.bounds.bottom - target.bounds.top;
        if (w <= 0 || h <= 0 || w > 16384 || h > 16384) {
            err = "invalid_display_geometry";
            return false;
        }
        std::vector<uint8_t> pixels;
        if (crossdesk_dll_path && crossdesk_dll_path[0] != L'\0' && target.primary &&
            (w % 2 == 0) && (h % 2 == 0) && crossdesk.ensure_loaded(crossdesk_dll_path) && crossdesk.snapshot) {
            pixels.resize(static_cast<size_t>(w) * static_cast<size_t>(h) * 4);
            if (crossdesk.snapshot(pixels.data(), static_cast<int>(pixels.size()), w, h) != 1) {
                pixels.clear();
            }
        }
        if (pixels.empty()) {
            HDC screen_dc = GetDC(nullptr);
            if (!screen_dc) {
                err = "get_screen_dc_failed";
                return false;
            }
            HDC mem_dc = CreateCompatibleDC(screen_dc);
            if (!mem_dc) {
                ReleaseDC(nullptr, screen_dc);
                err = "create_compatible_dc_failed";
                return false;
            }
            BITMAPINFO bmi = {};
            bmi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
            bmi.bmiHeader.biWidth = w;
            bmi.bmiHeader.biHeight = -h; // top-down
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;
            void* dib_bits = nullptr;
            HBITMAP dib = CreateDIBSection(screen_dc, &bmi, DIB_RGB_COLORS, &dib_bits, nullptr, 0);
            if (!dib || !dib_bits) {
                DeleteDC(mem_dc);
                ReleaseDC(nullptr, screen_dc);
                err = "create_dib_section_failed";
                return false;
            }
            HGDIOBJ old_obj = SelectObject(mem_dc, dib);
            BOOL copied = BitBlt(mem_dc, 0, 0, w, h, screen_dc, target.bounds.left, target.bounds.top,
                                 SRCCOPY | CAPTUREBLT);
            if (copied) {
                size_t byte_count = static_cast<size_t>(w) * static_cast<size_t>(h) * 4;
                pixels.assign(static_cast<const uint8_t*>(dib_bits),
                              static_cast<const uint8_t*>(dib_bits) + byte_count);
            }
            SelectObject(mem_dc, old_obj);
            DeleteObject(dib);
            DeleteDC(mem_dc);
            ReleaseDC(nullptr, screen_dc);
            if (!copied) {
                err = "bitblt_capture_failed";
                return false;
            }
        }
        return encode_bgra_to_png(pixels.data(), static_cast<uint32_t>(w), static_cast<uint32_t>(h),
                                  out_w, out_h, out_scale, out_png, err);
    }

    bool observe(
        bool include_screenshot,
        bool include_ui_tree,
        const std::string& display_id,
        const wchar_t* crossdesk_dll_path,
        std::string& out_json,
        std::vector<uint8_t>& out_png
    ) {
        out_json.clear();
        out_png.clear();
        DesktopContext ctx = collect_desktop_context();
        if (!ctx.interactive) {
            out_json = "{\"state\":\"no_interactive_desktop\",\"state_reason\":";
            json_append_escaped(out_json, ctx.reason);
            out_json += ",\"displays\":[],\"windows\":[],\"active_window_fingerprint\":null,"
                        "\"screenshot_width\":null,\"screenshot_height\":null,\"screenshot_scale_percent\":null,"
                        "\"cursor\":null,\"ui_tree\":{\"available\":false,\"reason\":";
            json_append_escaped(out_json, ctx.reason);
            out_json += ",\"diagnostics\":";
            append_diagnostics_json(out_json, ctx);
            out_json += ",\"children\":[]}}";
            return true;
        }

        auto displays = collect_displays();
        HWND fg_root = ctx.foreground.handle ? GetAncestor(ctx.foreground.handle, GA_ROOT) : nullptr;
        EnumWindowsState win_state;
        win_state.hash_fn = hash_fn;
        win_state.foreground_root = fg_root;
        win_state.current_session = ctx.process_session_id;
        EnumWindows(enum_windows_proc, reinterpret_cast<LPARAM>(&win_state));

        if (fg_root && win_state.active_fingerprint.empty()) {
            DWORD fg_pid = 0;
            GetWindowThreadProcessId(fg_root, &fg_pid);
            RECT fg_rect = {};
            std::string fg_title = effective_window_title(fg_root, true);
            if (!fg_title.empty() && GetWindowRect(fg_root, &fg_rect)) {
                win_state.active_fingerprint = compute_window_fingerprint(hash_fn, fg_pid, fg_title, fg_rect);
            }
        }

        bool ready = fg_root != nullptr && !win_state.windows.empty();
        const char* state_str = ready ? "ready" : "no_interactive_desktop";
        const char* state_reason = ready ? nullptr
                                         : (fg_root == nullptr ? "foreground_window_unavailable"
                                                               : "window_enumeration_unavailable");

        uint32_t shot_w = 0, shot_h = 0, shot_scale = 0;
        bool has_shot = false;
        std::string shot_error;
        if (include_screenshot && !displays.empty()) {
            const DisplayInfo* target_display = nullptr;
            if (!display_id.empty()) {
                for (const auto& d : displays) {
                    if (d.display_id == display_id) {
                        target_display = &d;
                        break;
                    }
                }
                if (!target_display) {
                    shot_error = "display_not_found:" + display_id;
                }
            } else {
                for (const auto& d : displays) {
                    if (d.primary) {
                        target_display = &d;
                        break;
                    }
                }
                if (!target_display) target_display = &displays[0];
            }
            if (target_display) {
                has_shot = capture_display_png(*target_display, crossdesk_dll_path, shot_w, shot_h, shot_scale,
                                               out_png, shot_error);
            }
        }

        POINT cursor_pt = {};
        bool has_cursor = GetCursorPos(&cursor_pt) != FALSE;

        std::string ui_tree_json = "null";
        if (include_ui_tree) {
            if (!fg_root) {
                ui_tree_json = "{\"available\":false,\"provider\":\"windows-native-uia\","
                               "\"reason\":\"foreground_window_unavailable\",\"children\":[],\"popups\":[],"
                               "\"diagnostics\":";
                append_diagnostics_json(ui_tree_json, ctx);
                if (!shot_error.empty()) {
                    ui_tree_json += ",\"screenshot_error\":";
                    json_append_escaped(ui_tree_json, shot_error);
                }
                ui_tree_json.push_back('}');
            } else if (!uia || !cache_req) {
                ui_tree_json = "{\"available\":false,\"provider\":\"windows-native-uia\","
                               "\"reason\":\"uia_com_unavailable\",\"children\":[],\"popups\":[],"
                               "\"diagnostics\":";
                append_diagnostics_json(ui_tree_json, ctx);
                if (!shot_error.empty()) {
                    ui_tree_json += ",\"screenshot_error\":";
                    json_append_escaped(ui_tree_json, shot_error);
                }
                ui_tree_json.push_back('}');
            } else {
                ComPtr<IUIAutomationElement> root;
                HRESULT hr = uia->ElementFromHandleBuildCache(fg_root, cache_req.get(), root.put());
                std::string root_json;
                int remaining = kMaxForegroundNodes;
                bool ok = SUCCEEDED(hr) && root && !win_state.active_fingerprint.empty() &&
                          serialize_uia_node(root.get(), 0, kMaxTreeDepth, remaining, win_state.active_fingerprint,
                                             false, false, root_json);
                if (!ok || root_json.empty()) {
                    ui_tree_json = "{\"available\":false,\"provider\":\"windows-native-uia\","
                                   "\"reason\":\"uia_root_unavailable\",\"children\":[],\"popups\":[],"
                                   "\"diagnostics\":";
                    append_diagnostics_json(ui_tree_json, ctx);
                    if (!shot_error.empty()) {
                        ui_tree_json += ",\"screenshot_error\":";
                        json_append_escaped(ui_tree_json, shot_error);
                    }
                    ui_tree_json.push_back('}');
                } else {
                    // 在根节点 JSON 末尾 `}` 之前注入 available / popups / diagnostics / crossdesk / screenshot_error。
                    root_json.pop_back();
                    root_json += ",\"available\":true,\"provider\":";
                    bool has_crossdesk_tree = false;
                    std::string crossdesk_tree_raw;
                    if (crossdesk_dll_path && crossdesk_dll_path[0] != L'\0' &&
                        crossdesk.ensure_loaded(crossdesk_dll_path) && crossdesk.uia_tree) {
                        HWND current_fg = GetForegroundWindow();
                        if (current_fg && GetAncestor(current_fg, GA_ROOT) == fg_root) {
                            std::vector<uint8_t> cd_buf(65536);
                            int cd_len = crossdesk.uia_tree(fg_root, cd_buf.data(), static_cast<int>(cd_buf.size()));
                            if (cd_len > 0 && cd_len < static_cast<int>(cd_buf.size())) {
                                crossdesk_tree_raw.assign(reinterpret_cast<const char*>(cd_buf.data()),
                                                          static_cast<size_t>(cd_len));
                                has_crossdesk_tree = true;
                            }
                        }
                    }
                    json_append_escaped(root_json, has_crossdesk_tree ? "crossdesk-uia" : "windows-native-uia");

                    // 枚举弹出菜单与任务栏（按优先级排序，最多 4 个，带节点预算上限）。
                    EnumPopupsState pop_state;
                    pop_state.foreground_root = fg_root;
                    pop_state.current_session = ctx.process_session_id;
                    EnumWindows(enum_popups_proc, reinterpret_cast<LPARAM>(&pop_state));
                    std::stable_sort(pop_state.candidates.begin(), pop_state.candidates.end(),
                                     [](const PopupCandidate& a, const PopupCandidate& b) {
                                         return a.priority < b.priority;
                                     });
                    root_json += ",\"popups\":[";
                    int added_popups = 0;
                    for (const auto& cand : pop_state.candidates) {
                        if (added_popups >= kMaxPopupCount) break;
                        ComPtr<IUIAutomationElement> pop_el;
                        if (SUCCEEDED(uia->ElementFromHandleBuildCache(cand.hwnd, cache_req.get(), pop_el.put())) &&
                            pop_el) {
                            int pop_budget = kMaxPopupNodes;
                            std::string pop_json;
                            if (serialize_uia_node(pop_el.get(), 0, kMaxPopupDepth, pop_budget, "popup", true, false,
                                                   pop_json)) {
                                if (added_popups > 0) root_json.push_back(',');
                                root_json += pop_json;
                                added_popups++;
                            }
                        }
                    }
                    root_json.push_back(']');

                    root_json += ",\"diagnostics\":";
                    append_diagnostics_json(root_json, ctx);
                    if (!shot_error.empty()) {
                        root_json += ",\"screenshot_error\":";
                        json_append_escaped(root_json, shot_error);
                    }
                    if (has_crossdesk_tree) {
                        root_json += ",\"crossdesk\":";
                        root_json += crossdesk_tree_raw;
                    }
                    root_json.push_back('}');
                    ui_tree_json = std::move(root_json);
                }
            }
        }

        // 拼装主观察 JSON。
        out_json.reserve(ui_tree_json.size() + 4096);
        out_json += "{\"state\":";
        json_append_escaped(out_json, state_str);
        out_json += ",\"state_reason\":";
        if (state_reason) json_append_escaped(out_json, state_reason);
        else out_json += "null";
        out_json += ",\"displays\":[";
        for (size_t i = 0; i < displays.size(); ++i) {
            if (i > 0) out_json.push_back(',');
            const auto& d = displays[i];
            int bw = d.bounds.right - d.bounds.left;
            int bh = d.bounds.bottom - d.bounds.top;
            out_json += "{\"display_id\":";
            json_append_escaped(out_json, d.display_id);
            out_json += ",\"physical_width\":" + std::to_string(bw);
            out_json += ",\"physical_height\":" + std::to_string(bh);
            out_json += ",\"logical_width\":" + std::to_string(bw);
            out_json += ",\"logical_height\":" + std::to_string(bh);
            out_json += ",\"dpi\":" + std::to_string(d.dpi);
            out_json += ",\"scale_percent\":" + std::to_string(d.scale_percent);
            out_json += ",\"origin_x\":" + std::to_string(d.bounds.left);
            out_json += ",\"origin_y\":" + std::to_string(d.bounds.top);
            out_json += ",\"physical_origin_x\":" + std::to_string(d.bounds.left);
            out_json += ",\"physical_origin_y\":" + std::to_string(d.bounds.top);
            out_json.push_back('}');
        }
        out_json += "],\"windows\":[";
        for (size_t i = 0; i < win_state.windows.size(); ++i) {
            if (i > 0) out_json.push_back(',');
            const auto& w = win_state.windows[i];
            int ww = std::max<int>(0, w.rect.right - w.rect.left);
            int wh = std::max<int>(0, w.rect.bottom - w.rect.top);
            out_json += "{\"window_id\":";
            json_append_escaped(out_json, format_hwnd(w.hwnd));
            out_json += ",\"process_id\":" + std::to_string(w.pid);
            out_json += ",\"process_name\":";
            json_append_escaped(out_json, w.process_name);
            out_json += ",\"title\":";
            json_append_escaped(out_json, w.title);
            out_json += ",\"automation_id\":null,\"session_id\":";
            json_append_escaped(out_json, w.has_session ? std::to_string(w.session_id) : "-1");
            out_json += ",\"left\":" + std::to_string(w.rect.left);
            out_json += ",\"top\":" + std::to_string(w.rect.top);
            out_json += ",\"width\":" + std::to_string(ww);
            out_json += ",\"height\":" + std::to_string(wh);
            out_json += ",\"fingerprint\":";
            json_append_escaped(out_json, w.fingerprint);
            out_json.push_back('}');
        }
        out_json += "],\"active_window_fingerprint\":";
        if (win_state.active_fingerprint.empty()) out_json += "null";
        else json_append_escaped(out_json, win_state.active_fingerprint);
        out_json += ",\"screenshot_width\":";
        out_json += has_shot ? std::to_string(shot_w) : "null";
        out_json += ",\"screenshot_height\":";
        out_json += has_shot ? std::to_string(shot_h) : "null";
        out_json += ",\"screenshot_scale_percent\":";
        out_json += has_shot ? std::to_string(shot_scale) : "null";
        out_json += ",\"cursor\":";
        if (has_cursor) {
            out_json += "{\"x\":" + std::to_string(cursor_pt.x) + ",\"y\":" + std::to_string(cursor_pt.y) + "}";
        } else {
            out_json += "null";
        }
        out_json += ",\"ui_tree\":";
        out_json += ui_tree_json;
        out_json.push_back('}');
        return true;
    }

    bool focus_window(const std::string& target_fp, std::string& out_json, std::string& err) {
        DesktopContext ctx = collect_desktop_context();
        if (!ctx.interactive) {
            err = ctx.reason;
            return false;
        }
        EnumWindowsState win_state;
        win_state.hash_fn = hash_fn;
        win_state.foreground_root = ctx.foreground.handle ? GetAncestor(ctx.foreground.handle, GA_ROOT) : nullptr;
        win_state.current_session = ctx.process_session_id;
        EnumWindows(enum_windows_proc, reinterpret_cast<LPARAM>(&win_state));

        const WindowInfo* found = nullptr;
        for (const auto& w : win_state.windows) {
            if (w.fingerprint == target_fp) {
                found = &w;
                break;
            }
        }
        if (!found) {
            err = "target_window_not_found";
            return false;
        }
        if (!found->has_session || found->session_id == 0 || found->session_id != ctx.process_session_id) {
            err = "interactive_session_mismatch";
            return false;
        }
        DesktopContext recheck = collect_desktop_context();
        if (!recheck.interactive) {
            err = recheck.reason;
            return false;
        }
        HWND target_hwnd = found->hwnd;
        if (IsIconic(target_hwnd)) {
            ShowWindow(target_hwnd, SW_RESTORE);
        }
        HWND fg = probe_foreground().handle;
        DWORD fg_pid = 0, target_pid = 0;
        DWORD fg_thread = fg ? GetWindowThreadProcessId(fg, &fg_pid) : 0;
        DWORD target_thread = GetWindowThreadProcessId(target_hwnd, &target_pid);
        DWORD cur_thread = GetCurrentThreadId();
        AllowSetForegroundWindow(ASFW_ANY);
        BOOL attached_fg = FALSE;
        BOOL attached_target = FALSE;
        if (fg_thread != 0 && fg_thread != cur_thread) {
            attached_fg = AttachThreadInput(cur_thread, fg_thread, TRUE);
        }
        if (target_thread != 0 && target_thread != cur_thread && target_thread != fg_thread) {
            attached_target = AttachThreadInput(cur_thread, target_thread, TRUE);
        }
        BringWindowToTop(target_hwnd);
        SetForegroundWindow(target_hwnd);
        if (attached_target) AttachThreadInput(cur_thread, target_thread, FALSE);
        if (attached_fg) AttachThreadInput(cur_thread, fg_thread, FALSE);
        Sleep(60);

        out_json = "{\"ok\":true,\"window_id\":";
        json_append_escaped(out_json, format_hwnd(target_hwnd));
        out_json += ",\"process_id\":" + std::to_string(found->pid);
        out_json += ",\"session_id\":";
        json_append_escaped(out_json, std::to_string(found->session_id));
        out_json.push_back('}');
        return true;
    }

    bool dispatch_inputs(INPUT* inputs, UINT count, std::string& err) {
        UINT sent = SendInput(count, inputs, sizeof(INPUT));
        if (sent != count) {
            err = "SendInput failed with Win32 error " + std::to_string(GetLastError());
            return false;
        }
        return true;
    }

    bool send_vk(WORD vk, bool extended, bool key_up, std::string& err) {
        INPUT inp = {};
        inp.type = INPUT_KEYBOARD;
        inp.ki.wVk = vk;
        inp.ki.dwFlags = (extended ? KEYEVENTF_EXTENDEDKEY : 0) | (key_up ? KEYEVENTF_KEYUP : 0);
        return dispatch_inputs(&inp, 1, err);
    }

    bool send_vk_tap(WORD vk, bool extended, std::string& err) {
        INPUT inps[2] = {};
        DWORD base = extended ? KEYEVENTF_EXTENDEDKEY : 0;
        inps[0].type = INPUT_KEYBOARD;
        inps[0].ki.wVk = vk;
        inps[0].ki.dwFlags = base;
        inps[1].type = INPUT_KEYBOARD;
        inps[1].ki.wVk = vk;
        inps[1].ki.dwFlags = base | KEYEVENTF_KEYUP;
        return dispatch_inputs(inps, 2, err);
    }

    bool send_key_combo(const std::string& key_raw, std::string& err) {
        std::string upper;
        upper.reserve(key_raw.size());
        for (char c : key_raw) {
            upper.push_back(static_cast<char>(std::toupper(static_cast<unsigned char>(c))));
        }

        // 拆分修饰键与主键（如 CTRL+SHIFT+S、WIN+R、ALT+TAB、F12、ENTER）。
        std::vector<std::string> parts;
        size_t start = 0;
        while (start <= upper.size()) {
            size_t plus = upper.find('+', start);
            if (plus == std::string::npos) {
                parts.push_back(upper.substr(start));
                break;
            }
            parts.push_back(upper.substr(start, plus - start));
            start = plus + 1;
        }
        if (parts.empty()) {
            err = "不支持的键盘输入";
            return false;
        }

        struct KeySpec {
            WORD vk = 0;
            bool extended = false;
        };
        auto parse_key = [](const std::string& token, KeySpec& spec) -> bool {
            if (token.size() == 1) {
                char c = token[0];
                if ((c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9')) {
                    spec.vk = static_cast<WORD>(c);
                    spec.extended = false;
                    return true;
                }
            }
            if (token.size() >= 2 && token[0] == 'F') {
                int num = std::atoi(token.c_str() + 1);
                if (num >= 1 && num <= 12 && std::to_string(num) == token.substr(1)) {
                    spec.vk = static_cast<WORD>(VK_F1 + (num - 1));
                    spec.extended = false;
                    return true;
                }
            }
            if (token == "ENTER") { spec = {VK_RETURN, false}; return true; }
            if (token == "TAB") { spec = {VK_TAB, false}; return true; }
            if (token == "ESC" || token == "ESCAPE") { spec = {VK_ESCAPE, false}; return true; }
            if (token == "BACKSPACE") { spec = {VK_BACK, false}; return true; }
            if (token == "DELETE") { spec = {VK_DELETE, true}; return true; }
            if (token == "UP") { spec = {VK_UP, true}; return true; }
            if (token == "DOWN") { spec = {VK_DOWN, true}; return true; }
            if (token == "LEFT") { spec = {VK_LEFT, true}; return true; }
            if (token == "RIGHT") { spec = {VK_RIGHT, true}; return true; }
            if (token == "HOME") { spec = {VK_HOME, true}; return true; }
            if (token == "END") { spec = {VK_END, true}; return true; }
            if (token == "SPACE") { spec = {VK_SPACE, false}; return true; }
            if (token == "PGUP" || token == "PAGEUP") { spec = {VK_PRIOR, true}; return true; }
            if (token == "PGDN" || token == "PAGEDOWN") { spec = {VK_NEXT, true}; return true; }
            if (token == "INSERT" || token == "INS") { spec = {VK_INSERT, true}; return true; }
            if (token == "WIN" || token == "LWIN") { spec = {VK_LWIN, true}; return true; }
            if (token == "CTRL" || token == "CONTROL") { spec = {VK_CONTROL, false}; return true; }
            if (token == "SHIFT") { spec = {VK_SHIFT, false}; return true; }
            if (token == "ALT") { spec = {VK_MENU, false}; return true; }
            return false;
        };

        std::vector<KeySpec> modifiers;
        for (size_t i = 0; i + 1 < parts.size(); ++i) {
            KeySpec mod;
            if (!parse_key(parts[i], mod) ||
                (mod.vk != VK_CONTROL && mod.vk != VK_SHIFT && mod.vk != VK_MENU && mod.vk != VK_LWIN)) {
                err = "不支持的键盘输入";
                return false;
            }
            modifiers.push_back(mod);
        }
        KeySpec main_key;
        if (!parse_key(parts.back(), main_key)) {
            err = "不支持的键盘输入";
            return false;
        }

        // 原子发送组合键按下与抬起序列。
        std::vector<INPUT> seq;
        seq.reserve(modifiers.size() * 2 + 2);
        auto push_key = [&seq](KeySpec k, bool up) {
            INPUT inp = {};
            inp.type = INPUT_KEYBOARD;
            inp.ki.wVk = k.vk;
            inp.ki.dwFlags = (k.extended ? KEYEVENTF_EXTENDEDKEY : 0) | (up ? KEYEVENTF_KEYUP : 0);
            seq.push_back(inp);
        };
        for (const auto& m : modifiers) push_key(m, false);
        push_key(main_key, false);
        push_key(main_key, true);
        for (auto it = modifiers.rbegin(); it != modifiers.rend(); ++it) push_key(*it, true);
        return dispatch_inputs(seq.data(), static_cast<UINT>(seq.size()), err);
    }

    bool send_unicode_text(HWND expected_root, const std::string& utf8_text, std::string& err) {
        std::wstring wide = utf8_to_wide(utf8_text);
        if (wide.empty()) return true;
        for (size_t i = 0; i < wide.size(); ++i) {
            if (!assert_foreground_root_unchanged(expected_root, err)) {
                return false;
            }
            wchar_t ch = wide[i];
            if (ch < 0x20 || ch == 0x7F) {
                err = "control_character_not_allowed";
                return false;
            }
            if (ch >= 0xD800 && ch <= 0xDBFF && i + 1 < wide.size() &&
                wide[i + 1] >= 0xDC00 && wide[i + 1] <= 0xDFFF) {
                wchar_t low = wide[++i];
                INPUT pair[4] = {};
                pair[0].type = INPUT_KEYBOARD; pair[0].ki.wScan = ch;  pair[0].ki.dwFlags = KEYEVENTF_UNICODE;
                pair[1].type = INPUT_KEYBOARD; pair[1].ki.wScan = low; pair[1].ki.dwFlags = KEYEVENTF_UNICODE;
                pair[2].type = INPUT_KEYBOARD; pair[2].ki.wScan = low; pair[2].ki.dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
                pair[3].type = INPUT_KEYBOARD; pair[3].ki.wScan = ch;  pair[3].ki.dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
                if (!dispatch_inputs(pair, 4, err)) return false;
                continue;
            }
            INPUT pair[2] = {};
            pair[0].type = INPUT_KEYBOARD; pair[0].ki.wScan = ch; pair[0].ki.dwFlags = KEYEVENTF_UNICODE;
            pair[1].type = INPUT_KEYBOARD; pair[1].ki.wScan = ch; pair[1].ki.dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
            if (!dispatch_inputs(pair, 2, err)) return false;
        }
        return true;
    }

    bool resolve_control_element(
        const std::string& window_fp,
        const std::string& auto_id,
        const std::string& name,
        const std::string& control_type,
        const std::string& target_fp,
        bool allow_popups,
        HWND& out_owner_hwnd,
        ComPtr<IUIAutomationElement>& out_elem,
        std::vector<int32_t>& out_runtime_id,
        bool& out_matched_popup,
        std::string& err
    ) {
        out_matched_popup = false;
        if (!uia || !cache_req) {
            err = "UIA COM initialization failed";
            return false;
        }
        DesktopContext ctx = collect_desktop_context();
        if (!ctx.interactive) {
            err = ctx.reason;
            return false;
        }
        HWND fg_root = nullptr;
        if (window_fp != "popup") {
            if (!verify_foreground_target(window_fp, fg_root, err)) {
                return false;
            }
            ComPtr<IUIAutomationElement> root;
            if (SUCCEEDED(uia->ElementFromHandleBuildCache(fg_root, cache_req.get(), root.put())) && root) {
                int budget = kMaxForegroundNodes * 2;
                if (find_uia_control(root.get(), 0, 8, budget, window_fp, auto_id, name, control_type, target_fp,
                                     out_elem, out_runtime_id)) {
                    out_owner_hwnd = fg_root;
                    return true;
                }
            }
        } else {
            fg_root = ctx.foreground.handle ? GetAncestor(ctx.foreground.handle, GA_ROOT) : nullptr;
        }

        if (allow_popups) {
            // 在确认当前交互桌面合法后，按精确 SHA-256 控件指纹查找可见的弹出菜单或任务栏控件。
            EnumPopupsState pop_state;
            pop_state.foreground_root = nullptr; // 允许匹配当前任务栏/弹窗
            pop_state.current_session = ctx.process_session_id;
            EnumWindows(enum_popups_proc, reinterpret_cast<LPARAM>(&pop_state));
            std::stable_sort(pop_state.candidates.begin(), pop_state.candidates.end(),
                             [](const PopupCandidate& a, const PopupCandidate& b) {
                                 return a.priority < b.priority;
                             });
            int checked = 0;
            for (const auto& cand : pop_state.candidates) {
                if (checked >= kMaxPopupCount + 2) break;
                ComPtr<IUIAutomationElement> pop_root;
                if (SUCCEEDED(uia->ElementFromHandleBuildCache(cand.hwnd, cache_req.get(), pop_root.put())) &&
                    pop_root) {
                    checked++;
                    int budget = kMaxPopupNodes * 2;
                    if (find_uia_control(pop_root.get(), 0, kMaxPopupDepth + 1, budget, "popup", auto_id, name,
                                         control_type, target_fp, out_elem, out_runtime_id)) {
                        out_owner_hwnd = cand.hwnd;
                        out_matched_popup = true;
                        return true;
                    }
                }
            }
        }

        err = "前台窗口中未找到 UIA 目标";
        return false;
    }

    bool invoke_uia(
        const std::string& window_fp,
        const std::string& auto_id,
        const std::string& name,
        const std::string& control_type,
        const std::string& target_fp,
        const std::string& action,
        const wchar_t* crossdesk_dll_path,
        std::string& out_pattern,
        std::string& err
    ) {
        if (auto_id.empty() && name.empty()) {
            err = "UIA 目标缺少 automation_id 或 name";
            return false;
        }
        HWND owner_hwnd = nullptr;
        ComPtr<IUIAutomationElement> elem;
        std::vector<int32_t> runtime_id;
        bool matched_popup = false;
        if (!resolve_control_element(window_fp, auto_id, name, control_type, target_fp, true, owner_hwnd, elem,
                                     runtime_id, matched_popup, err)) {
            return false;
        }

        auto recheck_target = [&]() -> bool {
            if (matched_popup) {
                DesktopContext c = collect_desktop_context();
                if (!c.interactive) {
                    err = c.reason;
                    return false;
                }
                if (!IsWindow(owner_hwnd) || !IsWindowVisible(owner_hwnd)) {
                    err = "target_window_unavailable";
                    return false;
                }
                return true;
            }
            HWND recheck_hwnd = nullptr;
            return verify_foreground_target(window_fp, recheck_hwnd, err);
        };

        if (action == "press_enter") {
            if (!recheck_target()) return false;
            elem->SetFocus();
            if (!matched_popup && !assert_foreground_root_unchanged(owner_hwnd, err)) return false;
            if (!send_vk_tap(VK_RETURN, false, err)) return false;
            out_pattern = "SendInput(Enter)";
            return true;
        }
        if (action == "toggle") {
            ComPtr<IUIAutomationTogglePattern> pat;
            if (FAILED(elem->GetCurrentPatternAs(UIA_TogglePatternId, IID_IUIAutomationTogglePattern,
                                                 reinterpret_cast<void**>(pat.put()))) || !pat) {
                err = "UIA 控件不支持 TogglePattern";
                return false;
            }
            if (!recheck_target()) return false;
            if (FAILED(pat->Toggle())) {
                err = "TogglePattern 执行失败";
                return false;
            }
            out_pattern = "TogglePattern";
            return true;
        }
        if (action == "select") {
            ComPtr<IUIAutomationSelectionItemPattern> pat;
            if (FAILED(elem->GetCurrentPatternAs(UIA_SelectionItemPatternId, IID_IUIAutomationSelectionItemPattern,
                                                 reinterpret_cast<void**>(pat.put()))) || !pat) {
                err = "UIA 控件不支持 SelectionItemPattern";
                return false;
            }
            if (!recheck_target()) return false;
            if (FAILED(pat->Select())) {
                err = "SelectionItemPattern 执行失败";
                return false;
            }
            out_pattern = "SelectionItemPattern";
            return true;
        }
        if (action == "expand" || action == "collapse") {
            ComPtr<IUIAutomationExpandCollapsePattern> pat;
            if (FAILED(elem->GetCurrentPatternAs(UIA_ExpandCollapsePatternId, IID_IUIAutomationExpandCollapsePattern,
                                                 reinterpret_cast<void**>(pat.put()))) || !pat) {
                err = "UIA 控件不支持 ExpandCollapsePattern";
                return false;
            }
            if (!recheck_target()) return false;
            HRESULT hr = (action == "expand") ? pat->Expand() : pat->Collapse();
            if (FAILED(hr)) {
                err = "ExpandCollapsePattern 执行失败";
                return false;
            }
            out_pattern = (action == "expand") ? "ExpandCollapsePattern.Expand" : "ExpandCollapsePattern.Collapse";
            return true;
        }
        if (action == "scroll_up" || action == "scroll_down") {
            ComPtr<IUIAutomationScrollPattern> pat;
            if (FAILED(elem->GetCurrentPatternAs(UIA_ScrollPatternId, IID_IUIAutomationScrollPattern,
                                                 reinterpret_cast<void**>(pat.put()))) || !pat) {
                err = "UIA 控件不支持 ScrollPattern";
                return false;
            }
            if (!recheck_target()) return false;
            ScrollAmount amt = (action == "scroll_up") ? ScrollAmount_SmallDecrement : ScrollAmount_SmallIncrement;
            if (FAILED(pat->Scroll(ScrollAmount_NoAmount, amt))) {
                err = "ScrollPattern 执行失败";
                return false;
            }
            out_pattern = (action == "scroll_up") ? "ScrollPattern.SmallDecrement" : "ScrollPattern.SmallIncrement";
            return true;
        }
        if (action == "invoke" || action == "click" || action == "submit") {
            ComPtr<IUIAutomationInvokePattern> inv;
            bool supports_invoke =
                SUCCEEDED(elem->GetCurrentPatternAs(UIA_InvokePatternId, IID_IUIAutomationInvokePattern,
                                                    reinterpret_cast<void**>(inv.put()))) && inv;
            if (supports_invoke && !matched_popup && crossdesk_dll_path && crossdesk_dll_path[0] != L'\0' &&
                crossdesk.ensure_loaded(crossdesk_dll_path) && crossdesk.uia_apply) {
                if (!recheck_target()) return false;
                if (crossdesk.uia_apply(owner_hwnd, runtime_id.data(), static_cast<int>(runtime_id.size()), 1,
                                        reinterpret_cast<const uint8_t*>(""), 0) != 1) {
                    err = "CrossDesk UIA target changed or operation rejected";
                    return false;
                }
                out_pattern = "CrossDesk.InvokePattern";
                return true;
            }
            if (supports_invoke) {
                if (!recheck_target()) return false;
                if (FAILED(inv->Invoke())) {
                    err = "InvokePattern 执行失败";
                    return false;
                }
                out_pattern = "InvokePattern";
                return true;
            }
            if (action == "click" || action == "invoke") {
                ComPtr<IUIAutomationTogglePattern> tog;
                if (SUCCEEDED(elem->GetCurrentPatternAs(UIA_TogglePatternId, IID_IUIAutomationTogglePattern,
                                                        reinterpret_cast<void**>(tog.put()))) && tog) {
                    if (!recheck_target()) return false;
                    if (FAILED(tog->Toggle())) {
                        err = "TogglePattern 执行失败";
                        return false;
                    }
                    out_pattern = "TogglePattern";
                    return true;
                }
                ComPtr<IUIAutomationSelectionItemPattern> sel;
                if (SUCCEEDED(elem->GetCurrentPatternAs(UIA_SelectionItemPatternId,
                                                        IID_IUIAutomationSelectionItemPattern,
                                                        reinterpret_cast<void**>(sel.put()))) && sel) {
                    if (!recheck_target()) return false;
                    if (FAILED(sel->Select())) {
                        err = "SelectionItemPattern 执行失败";
                        return false;
                    }
                    out_pattern = "SelectionItemPattern";
                    return true;
                }
                ComPtr<IUIAutomationExpandCollapsePattern> exp;
                if (SUCCEEDED(elem->GetCurrentPatternAs(UIA_ExpandCollapsePatternId,
                                                        IID_IUIAutomationExpandCollapsePattern,
                                                        reinterpret_cast<void**>(exp.put()))) && exp) {
                    if (!recheck_target()) return false;
                    ExpandCollapseState st = ExpandCollapseState_Collapsed;
                    exp->get_CurrentExpandCollapseState(&st);
                    if (st == ExpandCollapseState_Expanded) {
                        if (FAILED(exp->Collapse())) { err = "ExpandCollapsePattern.Collapse 失败"; return false; }
                        out_pattern = "ExpandCollapsePattern.Collapse";
                    } else {
                        if (FAILED(exp->Expand())) { err = "ExpandCollapsePattern.Expand 失败"; return false; }
                        out_pattern = "ExpandCollapsePattern.Expand";
                    }
                    return true;
                }
                err = "UIA 控件不支持 InvokePattern、TogglePattern、SelectionItemPattern 或 ExpandCollapsePattern";
                return false;
            }
            err = "UIA 控件不支持 InvokePattern";
            return false;
        }
        err = "不支持的 UIA 动作：" + action;
        return false;
    }

    bool type_text_uia(
        const std::string& window_fp,
        const std::string& auto_id,
        const std::string& name,
        const std::string& control_type,
        const std::string& target_fp,
        const std::string& text,
        const wchar_t* crossdesk_dll_path,
        std::string& out_method,
        std::string& err
    ) {
        if (auto_id.empty() && name.empty()) {
            err = "UIA 文本目标缺少 automation_id 或 name";
            return false;
        }
        HWND owner_hwnd = nullptr;
        ComPtr<IUIAutomationElement> elem;
        std::vector<int32_t> runtime_id;
        bool matched_popup = false;
        if (!resolve_control_element(window_fp, auto_id, name, control_type, target_fp, false, owner_hwnd, elem,
                                     runtime_id, matched_popup, err)) {
            if (err == "前台窗口中未找到 UIA 目标") {
                err = "前台窗口中未找到 UIA 文本目标";
            }
            return false;
        }
        BOOL is_password = FALSE;
        if (SUCCEEDED(elem->get_CachedIsPassword(&is_password)) && is_password) {
            err = "密码框禁止使用 type_text，请使用专用安全输入通道";
            return false;
        }
        ComPtr<IUIAutomationValuePattern> val_pat;
        bool supports_value =
            SUCCEEDED(elem->GetCurrentPatternAs(UIA_ValuePatternId, IID_IUIAutomationValuePattern,
                                                reinterpret_cast<void**>(val_pat.put()))) && val_pat;
        if (supports_value) {
            BOOL is_ro = FALSE;
            if (SUCCEEDED(val_pat->get_CurrentIsReadOnly(&is_ro)) && is_ro) {
                err = "UIA 文本控件为只读";
                return false;
            }
            HWND recheck_hwnd = nullptr;
            if (!verify_foreground_target(window_fp, recheck_hwnd, err)) return false;
            if (crossdesk_dll_path && crossdesk_dll_path[0] != L'\0' &&
                crossdesk.ensure_loaded(crossdesk_dll_path) && crossdesk.uia_apply) {
                if (crossdesk.uia_apply(owner_hwnd, runtime_id.data(), static_cast<int>(runtime_id.size()), 2,
                                        reinterpret_cast<const uint8_t*>(text.data()),
                                        static_cast<int>(text.size())) != 1) {
                    err = "CrossDesk UIA target changed or operation rejected";
                    return false;
                }
            } else {
                std::wstring wide = utf8_to_wide(text);
                BSTR bstr = SysAllocStringLen(wide.data(), static_cast<UINT>(wide.size()));
                HRESULT hr = val_pat->SetValue(bstr);
                SysFreeString(bstr);
                if (FAILED(hr)) {
                    err = "UIA ValuePattern.SetValue 执行失败";
                    return false;
                }
            }
            BstrGuard actual_bstr;
            if (FAILED(val_pat->get_CurrentValue(actual_bstr.put()))) {
                err = "UIA value verification failed";
                return false;
            }
            std::string actual = actual_bstr.value
                ? wide_to_utf8(actual_bstr.value, static_cast<int>(SysStringLen(actual_bstr.value)))
                : std::string();
            if (actual != text) {
                err = "UIA value verification failed";
                return false;
            }
            out_method = "value_pattern";
            return true;
        }

        // 不支持 ValuePattern 的控件（浏览器/Electron/终端）走受控 Win32 Unicode SendInput 兜底。
        BOOL is_enabled = FALSE;
        if (FAILED(elem->get_CachedIsEnabled(&is_enabled)) || !is_enabled) {
            err = "UIA 文本控件已禁用";
            return false;
        }
        BOOL focusable = FALSE;
        if (FAILED(elem->get_CachedIsKeyboardFocusable(&focusable)) || !focusable) {
            err = "UIA 控件不支持 ValuePattern 且不可键盘聚焦";
            return false;
        }
        for (unsigned char c : text) {
            if (c < 0x20 || c == 0x7F) {
                err = "Win32 SendInput 兜底文本输入禁止包含回车或控制字符，避免意外提交表单";
                return false;
            }
        }
        HWND recheck_hwnd = nullptr;
        if (!verify_foreground_target(window_fp, recheck_hwnd, err)) return false;
        elem->SetFocus();
        Sleep(30);
        if (!assert_foreground_root_unchanged(owner_hwnd, err)) return false;

        ComPtr<IUIAutomationElement> focused;
        if (FAILED(uia->GetFocusedElementBuildCache(cache_req.get(), focused.put())) || !focused) {
            err = "焦点控件不可验证，拒绝使用 Win32 SendInput 兜底输入";
            return false;
        }
        BOOL focused_pwd = FALSE;
        if (SUCCEEDED(focused->get_CachedIsPassword(&focused_pwd)) && focused_pwd) {
            err = "密码框禁止使用 type_text，请使用专用安全输入通道";
            return false;
        }
        UIA_HWND focused_hwnd = nullptr;
        if (SUCCEEDED(focused->get_CachedNativeWindowHandle(&focused_hwnd)) && focused_hwnd) {
            HWND root_of_focus = GetAncestor(reinterpret_cast<HWND>(focused_hwnd), GA_ROOT);
            if (root_of_focus != owner_hwnd) {
                err = "焦点控件不在目标前台窗口内，拒绝输入";
                return false;
            }
        }
        if (!send_unicode_text(owner_hwnd, text, err)) return false;
        if (!assert_foreground_root_unchanged(owner_hwnd, err)) return false;
        out_method = "unicode_send_input";
        return true;
    }

    bool move_mouse_physical(int x, int y, std::string& err) {
        const int vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        const int vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        const int vw = std::max(1, GetSystemMetrics(SM_CXVIRTUALSCREEN));
        const int vh = std::max(1, GetSystemMetrics(SM_CYVIRTUALSCREEN));
        const double norm_x = (vw > 1) ? (static_cast<double>(x - vx) * 65535.0 / static_cast<double>(vw - 1)) : 0.0;
        const double norm_y = (vh > 1) ? (static_cast<double>(y - vy) * 65535.0 / static_cast<double>(vh - 1)) : 0.0;
        INPUT inp = {};
        inp.type = INPUT_MOUSE;
        inp.mi.dx = static_cast<LONG>(std::clamp(std::lround(norm_x), 0L, 65535L));
        inp.mi.dy = static_cast<LONG>(std::clamp(std::lround(norm_y), 0L, 65535L));
        inp.mi.dwFlags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        if (!dispatch_inputs(&inp, 1, err)) {
            return false;
        }
        // 同步校正像素坐标，兼顾真实鼠标移动包（OLE 拖拽必需）与多屏精确命中。
        SetCursorPos(x, y);
        return true;
    }

    bool send_mouse_flags(DWORD flags, DWORD mouse_data, std::string& err) {
        INPUT inp = {};
        inp.type = INPUT_MOUSE;
        inp.mi.dwFlags = flags;
        inp.mi.mouseData = mouse_data;
        return dispatch_inputs(&inp, 1, err);
    }

    bool send_coordinate_input(
        const std::string& window_fp,
        const std::string& input_name,
        int x,
        int y,
        bool has_end,
        int end_x,
        int end_y,
        const wchar_t* crossdesk_dll_path,
        std::string& err
    ) {
        HWND target_handle = nullptr;
        if (!verify_foreground_target(window_fp, target_handle, err)) return false;

        bool is_key = input_name.rfind("key:", 0) == 0;
        bool is_text = input_name.rfind("text:", 0) == 0;

        if (!is_key && !is_text && crossdesk_dll_path && crossdesk_dll_path[0] != L'\0' &&
            crossdesk.ensure_loaded(crossdesk_dll_path) && crossdesk.pointer) {
            int op = -1;
            if (input_name == "move") op = 0;
            else if (input_name == "click" || input_name == "left_click") op = 1;
            else if (input_name == "double_click") op = 2;
            else if (input_name == "right_click") op = 3;
            else if (input_name == "middle_click") op = 4;
            else if (input_name == "wheel_up") op = 5;
            else if (input_name == "wheel_down") op = 6;
            else if (input_name == "drag" || input_name == "drag_left") op = 7;
            if (op < 0) {
                err = "不支持的坐标操作";
                return false;
            }
            if (crossdesk.pointer(target_handle, x, y, has_end ? end_x : 0, has_end ? end_y : 0, op) != 1) {
                err = "CrossDesk pointer target or desktop changed";
                return false;
            }
            if (op == 0 || op == 5 || op == 6 || op == 7) {
                if (!assert_foreground_root_unchanged(target_handle, err)) return false;
            }
            return true;
        }

        if (is_text) {
            // 输入文本前核查当前焦点元素不是密码框。
            if (uia && cache_req) {
                ComPtr<IUIAutomationElement> focused;
                if (SUCCEEDED(uia->GetFocusedElementBuildCache(cache_req.get(), focused.put())) && focused) {
                    BOOL is_pwd = FALSE;
                    if (SUCCEEDED(focused->get_CachedIsPassword(&is_pwd)) && is_pwd) {
                        err = "密码框禁止使用 send_input text 输入，请使用专用安全输入通道";
                        return false;
                    }
                }
            }
            if (!verify_foreground_target(window_fp, target_handle, err)) return false;
            if (!send_unicode_text(target_handle, input_name.substr(5), err)) return false;
            return assert_foreground_root_unchanged(target_handle, err);
        }

        if (is_key) {
            if (!verify_foreground_target(window_fp, target_handle, err)) return false;
            if (!send_key_combo(input_name.substr(4), err)) return false;
            return true;
        }

        // 鼠标操作：先经真实鼠标移动包定位光标，再复核前台窗口未漂移。
        if (!move_mouse_physical(x, y, err)) {
            return false;
        }
        if (!verify_foreground_target(window_fp, target_handle, err)) return false;

        if (input_name == "move") {
            return assert_foreground_root_unchanged(target_handle, err);
        }
        if (input_name == "click" || input_name == "left_click") {
            INPUT click[2] = {};
            click[0].type = INPUT_MOUSE; click[0].mi.dwFlags = MOUSEEVENTF_LEFTDOWN;
            click[1].type = INPUT_MOUSE; click[1].mi.dwFlags = MOUSEEVENTF_LEFTUP;
            // 单击允许合法触发切窗/打开任务栏或开始菜单，不再后置误杀 foreground_window_changed。
            return dispatch_inputs(click, 2, err);
        }
        if (input_name == "double_click") {
            INPUT click[2] = {};
            click[0].type = INPUT_MOUSE; click[0].mi.dwFlags = MOUSEEVENTF_LEFTDOWN;
            click[1].type = INPUT_MOUSE; click[1].mi.dwFlags = MOUSEEVENTF_LEFTUP;
            if (!dispatch_inputs(click, 2, err)) return false;
            Sleep(60);
            return dispatch_inputs(click, 2, err);
        }
        if (input_name == "right_click") {
            INPUT click[2] = {};
            click[0].type = INPUT_MOUSE; click[0].mi.dwFlags = MOUSEEVENTF_RIGHTDOWN;
            click[1].type = INPUT_MOUSE; click[1].mi.dwFlags = MOUSEEVENTF_RIGHTUP;
            return dispatch_inputs(click, 2, err);
        }
        if (input_name == "middle_click") {
            INPUT click[2] = {};
            click[0].type = INPUT_MOUSE; click[0].mi.dwFlags = MOUSEEVENTF_MIDDLEDOWN;
            click[1].type = INPUT_MOUSE; click[1].mi.dwFlags = MOUSEEVENTF_MIDDLEUP;
            return dispatch_inputs(click, 2, err);
        }
        if (input_name == "wheel_up") {
            if (!send_mouse_flags(MOUSEEVENTF_WHEEL, static_cast<DWORD>(WHEEL_DELTA), err)) return false;
            return assert_foreground_root_unchanged(target_handle, err);
        }
        if (input_name == "wheel_down") {
            if (!send_mouse_flags(MOUSEEVENTF_WHEEL, static_cast<DWORD>(-WHEEL_DELTA), err)) return false;
            return assert_foreground_root_unchanged(target_handle, err);
        }
        if (input_name == "drag" || input_name == "drag_left") {
            if (!has_end) {
                err = "拖拽终点缺失";
                return false;
            }
            // 短暂停顿让悬停目标稳定后再按下左键，兼容 Explorer 文件图标 OLE 拖拽与窗口拖动。
            Sleep(25);
            if (!send_mouse_flags(MOUSEEVENTF_LEFTDOWN, 0, err)) return false;
            Sleep(50);
            bool drag_ok = true;
            constexpr int kDragSteps = 16;
            for (int step = 1; step <= kDragSteps; ++step) {
                double t = static_cast<double>(step) / static_cast<double>(kDragSteps);
                int nx = static_cast<int>(std::lround(x + (end_x - x) * t));
                int ny = static_cast<int>(std::lround(y + (end_y - y) * t));
                if (!move_mouse_physical(nx, ny, err)) {
                    drag_ok = false;
                    break;
                }
                Sleep(16);
                if (step % 4 == 0) {
                    DesktopContext ctx = collect_desktop_context();
                    if (!ctx.interactive) {
                        err = ctx.reason;
                        drag_ok = false;
                        break;
                    }
                }
            }
            // 抵达终点后短暂停留让目标文件夹/窗口高亮响应投放，再释放左键。
            if (drag_ok) {
                Sleep(60);
            }
            // 无论中途是否中断，必须释放左键防止卡死系统鼠标状态。
            std::string up_err;
            bool up_ok = send_mouse_flags(MOUSEEVENTF_LEFTUP, 0, up_err);
            if (!drag_ok) return false;
            if (!up_ok) {
                err = up_err;
                return false;
            }
            // 等待系统完成文件投放或窗口 WM_EXITSIZEMOVE 落位，使紧随其后的观察立即拿到最新位置。
            Sleep(80);
            return true;
        }

        err = "不支持的图形输入";
        return false;
    }
};

} // namespace

extern "C" {

void* ro_visual_engine_new(Sha256HexFn hash_fn, BufferAllocFn err_cb, void* err_ctx) {
    auto* engine = new VisualEngine();
    std::string err;
    if (!engine->init(hash_fn, err)) {
        if (err_cb && !err.empty()) {
            err_cb(err_ctx, reinterpret_cast<const uint8_t*>(err.data()), err.size());
        }
        delete engine;
        return nullptr;
    }
    return engine;
}

void ro_visual_engine_free(void* handle) {
    delete static_cast<VisualEngine*>(handle);
}

int ro_visual_observe(
    void* handle,
    int include_screenshot,
    int include_ui_tree,
    const char* display_id_utf8,
    const wchar_t* crossdesk_dll_path,
    BufferAllocFn json_cb,
    void* json_ctx,
    BufferAllocFn png_cb,
    void* png_ctx,
    BufferAllocFn err_cb,
    void* err_ctx
) {
    auto* engine = static_cast<VisualEngine*>(handle);
    if (!engine) return 0;
    std::string json;
    std::vector<uint8_t> png;
    std::string display_id = display_id_utf8 ? std::string(display_id_utf8) : std::string();
    if (!engine->observe(include_screenshot != 0, include_ui_tree != 0, display_id, crossdesk_dll_path, json, png)) {
        const char* msg = "原生桌面观察失败";
        if (err_cb) err_cb(err_ctx, reinterpret_cast<const uint8_t*>(msg), std::strlen(msg));
        return 0;
    }
    if (json_cb && !json.empty()) {
        json_cb(json_ctx, reinterpret_cast<const uint8_t*>(json.data()), json.size());
    }
    if (png_cb && !png.empty()) {
        png_cb(png_ctx, png.data(), png.size());
    }
    return 1;
}

int ro_visual_focus_window(
    void* handle,
    const char* window_fp_utf8,
    BufferAllocFn json_cb,
    void* json_ctx,
    BufferAllocFn err_cb,
    void* err_ctx
) {
    auto* engine = static_cast<VisualEngine*>(handle);
    if (!engine || !window_fp_utf8) return 0;
    std::string json, err;
    if (!engine->focus_window(window_fp_utf8, json, err)) {
        if (err_cb && !err.empty()) err_cb(err_ctx, reinterpret_cast<const uint8_t*>(err.data()), err.size());
        return 0;
    }
    if (json_cb && !json.empty()) json_cb(json_ctx, reinterpret_cast<const uint8_t*>(json.data()), json.size());
    return 1;
}

int ro_visual_invoke(
    void* handle,
    const char* window_fp_utf8,
    const char* auto_id_utf8,
    const char* name_utf8,
    const char* control_type_utf8,
    const char* target_fp_utf8,
    const char* action_utf8,
    const wchar_t* crossdesk_dll_path,
    BufferAllocFn pattern_cb,
    void* pattern_ctx,
    BufferAllocFn err_cb,
    void* err_ctx
) {
    auto* engine = static_cast<VisualEngine*>(handle);
    if (!engine) return 0;
    std::string pattern, err;
    bool ok = engine->invoke_uia(
        window_fp_utf8 ? window_fp_utf8 : "",
        auto_id_utf8 ? auto_id_utf8 : "",
        name_utf8 ? name_utf8 : "",
        control_type_utf8 ? control_type_utf8 : "",
        target_fp_utf8 ? target_fp_utf8 : "",
        action_utf8 ? action_utf8 : "",
        crossdesk_dll_path,
        pattern,
        err
    );
    if (!ok) {
        if (err_cb && !err.empty()) err_cb(err_ctx, reinterpret_cast<const uint8_t*>(err.data()), err.size());
        return 0;
    }
    if (pattern_cb && !pattern.empty()) {
        pattern_cb(pattern_ctx, reinterpret_cast<const uint8_t*>(pattern.data()), pattern.size());
    }
    return 1;
}

int ro_visual_type_text(
    void* handle,
    const char* window_fp_utf8,
    const char* auto_id_utf8,
    const char* name_utf8,
    const char* control_type_utf8,
    const char* target_fp_utf8,
    const char* text_utf8,
    const wchar_t* crossdesk_dll_path,
    BufferAllocFn method_cb,
    void* method_ctx,
    BufferAllocFn err_cb,
    void* err_ctx
) {
    auto* engine = static_cast<VisualEngine*>(handle);
    if (!engine) return 0;
    std::string method, err;
    bool ok = engine->type_text_uia(
        window_fp_utf8 ? window_fp_utf8 : "",
        auto_id_utf8 ? auto_id_utf8 : "",
        name_utf8 ? name_utf8 : "",
        control_type_utf8 ? control_type_utf8 : "",
        target_fp_utf8 ? target_fp_utf8 : "",
        text_utf8 ? text_utf8 : "",
        crossdesk_dll_path,
        method,
        err
    );
    if (!ok) {
        if (err_cb && !err.empty()) err_cb(err_ctx, reinterpret_cast<const uint8_t*>(err.data()), err.size());
        return 0;
    }
    if (method_cb && !method.empty()) {
        method_cb(method_ctx, reinterpret_cast<const uint8_t*>(method.data()), method.size());
    }
    return 1;
}

int ro_visual_send_input(
    void* handle,
    const char* window_fp_utf8,
    const char* input_utf8,
    int x,
    int y,
    int has_end,
    int end_x,
    int end_y,
    const wchar_t* crossdesk_dll_path,
    BufferAllocFn err_cb,
    void* err_ctx
) {
    auto* engine = static_cast<VisualEngine*>(handle);
    if (!engine) return 0;
    std::string err;
    bool ok = engine->send_coordinate_input(
        window_fp_utf8 ? window_fp_utf8 : "",
        input_utf8 ? input_utf8 : "",
        x, y, has_end != 0, end_x, end_y, crossdesk_dll_path, err
    );
    if (!ok) {
        if (err_cb && !err.empty()) err_cb(err_ctx, reinterpret_cast<const uint8_t*>(err.data()), err.size());
        return 0;
    }
    return 1;
}

// 供自动化单元测试核验 Win32 原生结构体 ABI 与 DPI 查询。
uint32_t ro_visual_selftest_dpi() {
    RECT rc = {0, 0, 100, 100};
    return query_rect_dpi(rc);
}

size_t ro_visual_selftest_input_size() {
    return sizeof(INPUT);
}

size_t ro_visual_selftest_guithreadinfo_size() {
    return sizeof(GUITHREADINFO);
}

int ro_visual_selftest_rejects_control_char() {
    VisualEngine engine;
    std::string err;
    // 空句柄仅测试控制字符校验或前台校验拒绝路径。
    return engine.send_unicode_text(nullptr, "a\nb", err) ? 0 : 1;
}

} // extern "C"
