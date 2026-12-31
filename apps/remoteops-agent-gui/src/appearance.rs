//! Agent 界面的语义配色及可持久化外观偏好（静谧控制台 Quiet Console）。
use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, FontId, Shadow, Stroke, TextStyle, Vec2,
};
use serde::{Deserialize, Serialize};

/// 可持久化的界面外观偏好。
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    /// 跟随系统亮暗设置。
    #[default]
    System,
    /// 固定使用亮色主题。
    Light,
    /// 固定使用暗色主题。
    Dark,
}

impl Appearance {
    /// 返回当前外观偏好对应的国际化文案键。
    #[must_use]
    pub fn label_key(self) -> &'static str {
        match self {
            Self::System => "agent.preferences.system",
            Self::Light => "agent.preferences.light",
            Self::Dark => "agent.preferences.dark",
        }
    }

    /// 同步 egui 内容主题与原生窗口主题偏好。
    pub fn apply(self, ctx: &egui::Context) {
        let (preference, native) = match self {
            Self::System => (
                egui::ThemePreference::System,
                egui::SystemTheme::SystemDefault,
            ),
            Self::Light => (egui::ThemePreference::Light, egui::SystemTheme::Light),
            Self::Dark => (egui::ThemePreference::Dark, egui::SystemTheme::Dark),
        };
        ctx.set_theme(preference);
        ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(native));
        ctx.request_repaint();
    }
}

/// 静谧控制台语义色板，保留既有公开字段并补充卡片、托盘与语义浅底。
///
/// 外部调用方请统一通过 [`Palette::for_theme`] 或 [`Palette::current`] 获取色板，
/// 不要手写结构体字段字面量初始化。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    /// 主画布背景色。
    pub background: Color32,
    /// 底部操作托盘背景色。
    pub tray: Color32,
    /// 浮起卡片与弹窗表面色。
    pub surface: Color32,
    /// 内嵌横条、分段槽与悬停底色。
    pub surface_inset: Color32,
    /// 主文字色。
    pub text: Color32,
    /// 次级说明文字色。
    pub secondary: Color32,
    /// 三级弱化色，仅用于分隔符、箭头与版本尾注。
    pub tertiary: Color32,
    /// 常规 1px 边框色。
    pub border: Color32,
    /// 可交互控件强调边框色。
    pub border_strong: Color32,
    /// 品牌蓝强调色。
    pub accent: Color32,
    /// 品牌蓝浅底色。
    pub accent_soft: Color32,
    /// 品牌蓝浅底上的高对比文字色。
    pub accent_text: Color32,
    /// 成功状态主色。
    pub success: Color32,
    /// 成功状态浅底色。
    pub success_soft: Color32,
    /// 成功浅底上的高对比文字色。
    pub success_text: Color32,
    /// 高权限/重连警示琥珀主色。
    pub warning: Color32,
    /// 警示浅底色。
    pub warning_soft: Color32,
    /// 警示浅底上的高对比文字色。
    pub warning_text: Color32,
    /// 危险主色（实心停止按钮与错误标识）。
    pub danger: Color32,
    /// 危险浅底色。
    pub danger_surface: Color32,
    /// 危险浅底上的高对比文字色。
    pub danger_text: Color32,
    /// 当前是否为暗色主题。
    pub is_dark: bool,
}

impl Palette {
    /// 返回当前上下文有效主题对应的语义色板。
    #[must_use]
    pub fn current(ctx: &egui::Context) -> Self {
        Self::for_theme(ctx.theme())
    }

    /// 按亮/暗主题构造静谧控制台精确色板。
    #[must_use]
    pub fn for_theme(theme: egui::Theme) -> Self {
        if theme == egui::Theme::Dark {
            Self {
                background: Color32::from_rgb(15, 17, 21),      // #0F1115
                tray: Color32::from_rgb(11, 13, 16),            // #0B0D10
                surface: Color32::from_rgb(23, 26, 32),         // #171A20
                surface_inset: Color32::from_rgb(29, 33, 41),   // #1D2129
                text: Color32::from_rgb(232, 235, 240),         // #E8EBF0
                secondary: Color32::from_rgb(154, 163, 178),    // #9AA3B2
                tertiary: Color32::from_rgb(107, 116, 132),     // #6B7484
                border: Color32::from_rgb(38, 43, 52),          // #262B34
                border_strong: Color32::from_rgb(53, 60, 72),   // #353C48
                accent: Color32::from_rgb(76, 141, 255),        // #4C8DFF
                accent_soft: Color32::from_rgb(22, 35, 61),     // #16233D
                accent_text: Color32::from_rgb(141, 181, 255),  // #8DB5FF
                success: Color32::from_rgb(52, 199, 123),       // #34C77B
                success_soft: Color32::from_rgb(17, 40, 28),    // #11281C
                success_text: Color32::from_rgb(95, 217, 154),  // #5FD99A
                warning: Color32::from_rgb(240, 169, 59),       // #F0A93B
                warning_soft: Color32::from_rgb(43, 33, 18),    // #2B2112
                warning_text: Color32::from_rgb(244, 190, 106), // #F4BE6A
                danger: Color32::from_rgb(217, 48, 54),         // #D93036
                danger_surface: Color32::from_rgb(46, 22, 24),  // #2E1618
                danger_text: Color32::from_rgb(255, 138, 138),  // #FF8A8A
                is_dark: true,
            }
        } else {
            Self {
                background: Color32::from_rgb(244, 245, 247), // #F4F5F7
                tray: Color32::from_rgb(236, 238, 241),       // #ECEEF1
                surface: Color32::from_rgb(255, 255, 255),    // #FFFFFF
                surface_inset: Color32::from_rgb(246, 247, 249), // #F6F7F9
                text: Color32::from_rgb(14, 23, 38),          // #0E1726
                secondary: Color32::from_rgb(91, 101, 118),   // #5B6576
                tertiary: Color32::from_rgb(138, 147, 163),   // #8A93A3
                border: Color32::from_rgb(226, 229, 234),     // #E2E5EA
                border_strong: Color32::from_rgb(205, 210, 218), // #CDD2DA
                accent: Color32::from_rgb(37, 99, 235),       // #2563EB
                accent_soft: Color32::from_rgb(234, 241, 254), // #EAF1FE
                accent_text: Color32::from_rgb(29, 78, 216),  // #1D4ED8
                success: Color32::from_rgb(22, 163, 74),      // #16A34A
                success_soft: Color32::from_rgb(231, 246, 236), // #E7F6EC
                success_text: Color32::from_rgb(20, 122, 58), // #147A3A
                warning: Color32::from_rgb(217, 119, 6),      // #D97706
                warning_soft: Color32::from_rgb(253, 243, 225), // #FDF3E1
                warning_text: Color32::from_rgb(180, 83, 9),  // #B45309
                danger: Color32::from_rgb(220, 38, 38),       // #DC2626
                danger_surface: Color32::from_rgb(253, 236, 236), // #FDECEC
                danger_text: Color32::from_rgb(185, 28, 28),  // #B91C1C
                is_dark: false,
            }
        }
    }

    /// 卡片阴影：亮色轻柔微浮，暗色不加阴影仅靠层次与边框区分。
    #[must_use]
    pub const fn card_shadow(self) -> Shadow {
        if self.is_dark {
            Shadow::NONE
        } else {
            Shadow {
                offset: [0, 2],
                blur: 8,
                spread: 0,
                color: Color32::from_black_alpha(15),
            }
        }
    }

    /// 弹窗阴影，统一亮暗两套模态层高度感。
    #[must_use]
    pub const fn modal_shadow(self) -> Shadow {
        Shadow {
            offset: [0, 12],
            blur: 32,
            spread: 0,
            color: Color32::from_black_alpha(if self.is_dark { 120 } else { 41 }),
        }
    }

    /// 模态遮罩底色。
    #[must_use]
    pub fn scrim(self) -> Color32 {
        if self.is_dark {
            Color32::from_black_alpha(140)
        } else {
            Color32::from_rgba_unmultiplied(15, 23, 42, 97)
        }
    }
}

/// 为亮/暗双主题安装静谧控制台的全局样式、整数字号阶梯与细滚动条。
pub fn install_style(ctx: &egui::Context) {
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        let colors = Palette::for_theme(theme);
        let mut style = (*ctx.style_of(theme)).clone();
        style.animation_time = 0.12;
        style.spacing.item_spacing = Vec2::new(8.0, 8.0);
        style.spacing.button_padding = Vec2::new(12.0, 6.0);
        style.spacing.interact_size = Vec2::new(34.0, 32.0);
        style.spacing.scroll = egui::style::ScrollStyle::thin();

        style.text_styles.insert(
            TextStyle::Heading,
            FontId::new(17.0, FontFamily::Name("semibold".into())),
        );
        style
            .text_styles
            .insert(TextStyle::Body, FontId::new(14.0, FontFamily::Proportional));
        style.text_styles.insert(
            TextStyle::Button,
            FontId::new(13.0, FontFamily::Name("semibold".into())),
        );
        style.text_styles.insert(
            TextStyle::Small,
            FontId::new(12.0, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Monospace,
            FontId::new(13.0, FontFamily::Name("code".into())),
        );

        style.visuals.panel_fill = colors.background;
        style.visuals.window_fill = colors.surface;
        style.visuals.window_stroke = Stroke::new(1.0, colors.border);
        style.visuals.window_corner_radius = CornerRadius::same(14);
        style.visuals.window_shadow = colors.modal_shadow();
        style.visuals.menu_corner_radius = CornerRadius::same(10);
        style.visuals.popup_shadow = colors.modal_shadow();
        style.visuals.faint_bg_color = colors.surface_inset;
        style.visuals.extreme_bg_color = colors.surface_inset;
        style.visuals.override_text_color = None;
        style.visuals.hyperlink_color = colors.accent_text;
        style.visuals.selection.bg_fill = colors.accent_soft;
        style.visuals.selection.stroke = Stroke::new(1.0, colors.accent_text);

        style.visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);
        style.visuals.widgets.noninteractive.bg_fill = colors.surface;
        style.visuals.widgets.noninteractive.weak_bg_fill = colors.surface;
        style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, colors.border);
        style.visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, colors.text);

        for widget in [
            &mut style.visuals.widgets.inactive,
            &mut style.visuals.widgets.hovered,
            &mut style.visuals.widgets.active,
            &mut style.visuals.widgets.open,
        ] {
            widget.corner_radius = CornerRadius::same(8);
            widget.fg_stroke = Stroke::new(1.0, colors.text);
            widget.bg_stroke = Stroke::new(1.0, colors.border_strong);
            widget.expansion = 0.0;
        }
        style.visuals.widgets.inactive.bg_fill = colors.surface;
        style.visuals.widgets.inactive.weak_bg_fill = colors.surface;
        style.visuals.widgets.hovered.bg_fill = colors.surface_inset;
        style.visuals.widgets.hovered.weak_bg_fill = colors.surface_inset;
        style.visuals.widgets.active.bg_fill = colors.surface_inset;
        style.visuals.widgets.active.weak_bg_fill = colors.surface_inset;
        style.visuals.widgets.active.bg_stroke = Stroke::new(1.0, colors.accent);
        style.visuals.widgets.open.bg_fill = colors.surface_inset;
        style.visuals.widgets.open.weak_bg_fill = colors.surface_inset;

        ctx.set_style_of(theme, style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_follows_os_and_manual_preference_overrides_it() {
        let ctx = egui::Context::default();
        install_style(&ctx);
        Appearance::System.apply(&ctx);
        let _ = ctx.run_ui(
            egui::RawInput {
                system_theme: Some(egui::Theme::Dark),
                ..Default::default()
            },
            |_| {},
        );
        assert_eq!(
            Palette::current(&ctx).background,
            Palette::for_theme(egui::Theme::Dark).background
        );
        let _ = ctx.run_ui(
            egui::RawInput {
                system_theme: Some(egui::Theme::Light),
                ..Default::default()
            },
            |_| {},
        );
        assert_eq!(ctx.theme(), egui::Theme::Light);
        Appearance::Dark.apply(&ctx);
        assert_eq!(ctx.theme(), egui::Theme::Dark);
        Appearance::System.apply(&ctx);
        assert_eq!(ctx.theme(), egui::Theme::Light);
    }

    #[test]
    fn quiet_console_elevation_hierarchy_is_consistent_in_both_themes() {
        let light = Palette::for_theme(egui::Theme::Light);
        let dark = Palette::for_theme(egui::Theme::Dark);
        assert_eq!(light.surface, Color32::WHITE);
        assert!(light.surface.r() > light.background.r());
        assert!(light.background.r() > light.tray.r());
        assert_ne!(light.card_shadow(), Shadow::NONE);

        assert!(dark.surface.r() > dark.background.r());
        assert!(dark.background.r() > dark.tray.r());
        assert_eq!(dark.card_shadow(), Shadow::NONE);
    }

    fn srgb_channel_linear(channel: u8) -> f64 {
        let srgb = f64::from(channel) / 255.0;
        if srgb <= 0.04045 {
            srgb / 12.92
        } else {
            ((srgb + 0.055) / 1.055).powf(2.4)
        }
    }

    fn relative_luminance(color: Color32) -> f64 {
        0.2126 * srgb_channel_linear(color.r())
            + 0.7152 * srgb_channel_linear(color.g())
            + 0.0722 * srgb_channel_linear(color.b())
    }

    fn wcag_contrast_ratio(foreground: Color32, background: Color32) -> f64 {
        let l1 = relative_luminance(foreground);
        let l2 = relative_luminance(background);
        let (lighter, darker) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (lighter + 0.05) / (darker + 0.05)
    }

    #[test]
    fn wcag_contrast_ratios_meet_aa_for_key_text_and_buttons_in_both_themes() {
        assert!((wcag_contrast_ratio(Color32::BLACK, Color32::WHITE) - 21.0).abs() < 0.01);
        // 核实旧版亮色白字配 #D97706 确实低于 4.5:1，确保测试有效捕获回归。
        assert!(wcag_contrast_ratio(Color32::WHITE, Color32::from_rgb(217, 119, 6)) < 4.5);

        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let palette = Palette::for_theme(theme);
            let (warn_fill, warn_text) = crate::ui_kit::warning_button_colors(palette);
            let (danger_fill, danger_text) = crate::ui_kit::danger_button_colors(palette);
            let (soft_fill, soft_text) = crate::ui_kit::soft_button_colors(palette);

            let pairs = [
                ("text/background", palette.text, palette.background),
                ("text/surface", palette.text, palette.surface),
                ("text/surface_inset", palette.text, palette.surface_inset),
                ("text/tray", palette.text, palette.tray),
                (
                    "secondary/background",
                    palette.secondary,
                    palette.background,
                ),
                ("secondary/surface", palette.secondary, palette.surface),
                (
                    "secondary/surface_inset",
                    palette.secondary,
                    palette.surface_inset,
                ),
                ("secondary/tray", palette.secondary, palette.tray),
                (
                    "accent_text/accent_soft",
                    palette.accent_text,
                    palette.accent_soft,
                ),
                ("accent_text/surface", palette.accent_text, palette.surface),
                (
                    "success_text/success_soft",
                    palette.success_text,
                    palette.success_soft,
                ),
                (
                    "success_text/surface",
                    palette.success_text,
                    palette.surface,
                ),
                (
                    "warning_text/warning_soft",
                    palette.warning_text,
                    palette.warning_soft,
                ),
                (
                    "warning_text/surface",
                    palette.warning_text,
                    palette.surface,
                ),
                (
                    "danger_text/danger_surface",
                    palette.danger_text,
                    palette.danger_surface,
                ),
                ("danger_text/surface", palette.danger_text, palette.surface),
                ("warning_button", warn_text, warn_fill),
                ("danger_button", danger_text, danger_fill),
                ("soft_button", soft_text, soft_fill),
            ];
            for (name, fg, bg) in pairs {
                let ratio = wcag_contrast_ratio(fg, bg);
                assert!(
                    ratio >= 4.5,
                    "{theme:?} {name} contrast {ratio:.2}:1 below WCAG AA 4.5:1 ({fg:?} on {bg:?})"
                );
            }
        }
    }
}
