//! 静谧控制台无状态绘制助手；仅封装视觉控件与原子样式，不持有业务状态。
use crate::appearance::Palette;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontFamily, FontId, Frame, Layout,
    Margin, Modal, Response, RichText, Sense, Stroke, StrokeKind, Vec2, text::LayoutJob,
};
use egui_phosphor::regular as icons;
use std::time::Duration;

/// 语义色调，统一映射到浅底、高对比文字色和强调描边。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// 中性灰阶。
    Neutral,
    /// 品牌蓝。
    Accent,
    /// 成功绿。
    Success,
    /// 高权限/重连琥珀色。
    Warning,
    /// 危险红。
    Danger,
}

impl Tone {
    /// 返回 `(浅底色, 文字/图标色, 强调描边色)`。
    #[must_use]
    pub const fn colors(self, palette: Palette) -> (Color32, Color32, Color32) {
        match self {
            Self::Neutral => (palette.surface_inset, palette.secondary, palette.border),
            Self::Accent => (palette.accent_soft, palette.accent_text, palette.accent),
            Self::Success => (palette.success_soft, palette.success_text, palette.success),
            Self::Warning => (palette.warning_soft, palette.warning_text, palette.warning),
            Self::Danger => (palette.danger_surface, palette.danger_text, palette.danger),
        }
    }
}

/// 构造 Semibold 字族的整数字号字体。
#[must_use]
pub fn semibold_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}

/// 构造等宽代码字族的整数字号字体。
#[must_use]
pub fn code_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("code".into()))
}

/// 构造正文字族的整数字号字体。
#[must_use]
pub fn body_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

/// 绘制实心状态点与外圈浅晕；`breathing` 仅在待机态启用柔和呼吸。
#[allow(clippy::cast_possible_truncation)]
pub fn status_dot(
    ui: &mut egui::Ui,
    core_color: Color32,
    halo_color: Color32,
    diameter: f32,
    halo: f32,
    breathing: bool,
) {
    let max_halo = if breathing { halo + 1.5 } else { halo };
    let box_side = diameter + max_halo * 2.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(box_side), Sense::hover());
    let extra = if breathing {
        let time = ui.input(|input| input.time) as f32;
        let wave = f32::midpoint((time * std::f32::consts::TAU / 2.4).sin(), 1.0);
        if ui.is_rect_visible(rect) && !ui.input(|i| i.viewport().minimized.unwrap_or(false)) {
            ui.ctx().request_repaint_after(Duration::from_millis(120));
        }
        wave * 1.5
    } else {
        0.0
    };
    let core_radius = diameter * 0.5;
    ui.painter()
        .circle_filled(rect.center(), core_radius + halo + extra, halo_color);
    ui.painter()
        .circle_filled(rect.center(), core_radius, core_color);
}

/// 返回浅强调按钮的 `(背景色, 文字色)`，亮暗两主题对比度均 ≥ 4.5:1。
#[must_use]
pub(crate) const fn soft_button_colors(palette: Palette) -> (Color32, Color32) {
    (palette.accent_soft, palette.accent_text)
}

/// 返回危险实心按钮的 `(背景色, 文字色)`，亮暗两主题对比度均 ≥ 4.5:1。
#[must_use]
pub(crate) const fn danger_button_colors(palette: Palette) -> (Color32, Color32) {
    (palette.danger, Color32::WHITE)
}

/// 返回琥珀色警示确认按钮的 `(背景色, 文字色)`，亮暗两主题对比度均 ≥ 4.5:1。
#[must_use]
pub(crate) const fn warning_button_colors(palette: Palette) -> (Color32, Color32) {
    if palette.is_dark {
        (palette.warning, Color32::from_rgb(24, 18, 9))
    } else {
        (palette.warning_text, Color32::WHITE)
    }
}

/// 绘制可见的 2px 品牌蓝键盘焦点外框。
fn paint_focus_ring(
    ui: &egui::Ui,
    palette: Palette,
    rect: egui::Rect,
    corner_radius: CornerRadius,
    kind: StrokeKind,
) {
    ui.painter()
        .rect_stroke(rect, corner_radius, Stroke::new(2.0, palette.accent), kind);
}

/// 按字号精确测量语义胶囊宽度，便于页眉在双胶囊场景下预留空间。
#[must_use]
pub(crate) fn measure_pill_width(
    ui: &egui::Ui,
    tone: Tone,
    icon: Option<&str>,
    text: &str,
    text_size: f32,
) -> f32 {
    let font = if tone == Tone::Neutral {
        body_font(text_size)
    } else {
        semibold_font(text_size)
    };
    let icon_w = icon.map_or(0.0, |glyph| {
        ui.painter()
            .layout_no_wrap(glyph.to_owned(), body_font(text_size), Color32::TRANSPARENT)
            .size()
            .x
    });
    let text_w = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, Color32::TRANSPARENT)
        .size()
        .x;
    let gap = if icon.is_some() { 5.0 } else { 0.0 };
    let pad_x = if text_size <= 11.0 { 7.0 } else { 9.0 };
    pad_x * 2.0 + icon_w + gap + text_w
}

/// 绘制语义胶囊（按字号精准测量尺寸，兼容左右两种流式布局）；`text_size` 可按场景选 11/12/14。
pub fn pill(
    ui: &mut egui::Ui,
    palette: Palette,
    tone: Tone,
    icon: Option<&str>,
    text: &str,
    text_size: f32,
) -> Response {
    let (bg, fg, border) = tone.colors(palette);
    let stroke = if tone == Tone::Neutral {
        Stroke::new(1.0, border)
    } else {
        Stroke::NONE
    };
    let font = if tone == Tone::Neutral {
        body_font(text_size)
    } else {
        semibold_font(text_size)
    };
    let icon_galley = icon.map(|glyph| {
        ui.painter()
            .layout_no_wrap(glyph.to_owned(), body_font(text_size), fg)
    });
    let text_galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
    let gap = if icon_galley.is_some() { 5.0 } else { 0.0 };
    let icon_w = icon_galley.as_ref().map_or(0.0, |galley| galley.size().x);
    let pad_x = if text_size <= 11.0 { 7.0 } else { 9.0 };
    let height = (text_size + 10.0).max(20.0);
    let width = pad_x * 2.0 + icon_w + gap + text_galley.size().x;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    if ui.is_rect_visible(rect) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let radius = ((height * 0.5).round() as u8).clamp(8, 14);
        ui.painter().rect(
            rect,
            CornerRadius::same(radius),
            bg,
            stroke,
            StrokeKind::Inside,
        );
        let mut x = rect.left() + pad_x;
        if let Some(galley) = icon_galley {
            let pos = egui::pos2(x, rect.center().y - galley.size().y * 0.5);
            ui.painter().galley(pos, galley, fg);
            x += icon_w + gap;
        }
        let text_pos = egui::pos2(x, rect.center().y - text_galley.size().y * 0.5);
        ui.painter().galley(text_pos, text_galley, fg);
    }
    response
}

/// 构造统一白底卡片外框（圆角 12、1px 边框与轻柔阴影）。
pub fn card_frame(palette: Palette) -> Frame {
    Frame::new()
        .fill(palette.surface)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(CornerRadius::same(12))
        .shadow(palette.card_shadow())
}

/// 构造内嵌小横条外框（圆角 10、浅灰底与 1px 边框）。
pub fn strip_frame(palette: Palette) -> Frame {
    Frame::new()
        .fill(palette.surface_inset)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 7))
}

/// 绘制圆角图标底块（默认 34px、圆角 9）。
pub fn icon_tile(
    ui: &mut egui::Ui,
    palette: Palette,
    tone: Tone,
    icon: &str,
    tile_size: f32,
    icon_size: f32,
) {
    let (bg, fg, _) = tone.colors(palette);
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(tile_size), Sense::hover());
    let radius = if tile_size >= 34.0 { 9 } else { 8 };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(radius), bg);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        icon,
        body_font(icon_size),
        fg,
    );
}

/// 绘制可点击列表行（无外框，悬停填充 `surface_inset`）。
pub fn list_row(
    ui: &mut egui::Ui,
    palette: Palette,
    id_salt: &str,
    inner_margin: Margin,
    add_contents: impl FnOnce(&mut egui::Ui),
) -> Response {
    interactive_frame(
        ui,
        palette,
        Frame::new()
            .fill(Color32::TRANSPARENT)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(inner_margin),
        palette.surface_inset,
        id_salt,
        add_contents,
    )
}

/// 绘制独立可点击卡片行（白底卡片 + 悬停填充 `surface_inset`）。
pub fn card_row(
    ui: &mut egui::Ui,
    palette: Palette,
    id_salt: &str,
    inner_margin: Margin,
    add_contents: impl FnOnce(&mut egui::Ui),
) -> Response {
    interactive_frame(
        ui,
        palette,
        card_frame(palette).inner_margin(inner_margin),
        palette.surface_inset,
        id_salt,
        add_contents,
    )
}

fn interactive_frame(
    ui: &mut egui::Ui,
    palette: Palette,
    frame: Frame,
    hover_fill: Color32,
    id_salt: &str,
    add_contents: impl FnOnce(&mut egui::Ui),
) -> Response {
    let corner_radius = frame.corner_radius;
    let mut prepared = frame.begin(ui);
    prepared
        .content_ui
        .set_width(prepared.content_ui.available_width());
    add_contents(&mut prepared.content_ui);
    let space = prepared.allocate_space(ui);
    let response = ui.interact(space.rect, ui.make_persistent_id(id_salt), Sense::click());
    if response.hovered() && ui.is_enabled() {
        prepared.frame.fill = hover_fill;
    }
    prepared.paint(ui);
    if response.has_focus() {
        paint_focus_ring(ui, palette, space.rect, corner_radius, StrokeKind::Inside);
    }
    if ui.is_enabled() {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

/// 绘制浅强调按钮（如“复制控制码”主操作）。
pub fn soft_button(
    ui: &mut egui::Ui,
    palette: Palette,
    icon: Option<&str>,
    label: &str,
    min_height: f32,
) -> Response {
    let (bg_fill, fg_color) = soft_button_colors(palette);
    let text = match icon {
        Some(icon) => format!("{icon}  {label}"),
        None => label.to_owned(),
    };
    let response = ui
        .scope(|ui| {
            ui.spacing_mut().button_padding = Vec2::new(14.0, 6.0);
            let style = ui.style_mut();
            style.visuals.widgets.inactive.bg_fill = bg_fill;
            style.visuals.widgets.inactive.weak_bg_fill = bg_fill;
            style.visuals.widgets.inactive.bg_stroke = Stroke::NONE;
            style.visuals.widgets.hovered.bg_fill = bg_fill;
            style.visuals.widgets.hovered.weak_bg_fill = bg_fill;
            style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, palette.accent);
            style.visuals.widgets.active.bg_fill = bg_fill;
            style.visuals.widgets.active.weak_bg_fill = bg_fill;
            style.visuals.widgets.active.bg_stroke = Stroke::new(1.0, palette.accent);
            ui.add(
                egui::Button::new(
                    RichText::new(text)
                        .font(semibold_font(13.0))
                        .color(fg_color),
                )
                .corner_radius(CornerRadius::same(8))
                .min_size(Vec2::new(0.0, min_height)),
            )
        })
        .inner;
    if response.has_focus() {
        paint_focus_ring(
            ui,
            palette,
            response.rect,
            CornerRadius::same(8),
            StrokeKind::Outside,
        );
    }
    if ui.is_enabled() {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

fn paint_ghost_badge(
    ui: &egui::Ui,
    palette: Palette,
    x: f32,
    center_y: f32,
    badge_w: f32,
    galley: std::sync::Arc<egui::Galley>,
) {
    let badge_h = 17.0;
    let badge_rect = egui::Rect::from_min_size(
        egui::pos2(x, center_y - badge_h * 0.5),
        Vec2::new(badge_w, badge_h),
    );
    ui.painter()
        .rect_filled(badge_rect, CornerRadius::same(9), palette.accent);
    let text_pos = egui::pos2(
        badge_rect.center().x - galley.size().x * 0.5,
        badge_rect.center().y - galley.size().y * 0.5,
    );
    ui.painter().galley(text_pos, galley, Color32::WHITE);
}

/// 绘制无边框幽灵按钮，支持可选文字与数字未读徽章，兼容左右两种流式布局。
pub fn ghost_button(
    ui: &mut egui::Ui,
    palette: Palette,
    id_salt: &str,
    icon: Option<&str>,
    label: Option<&str>,
    badge: Option<usize>,
    min_height: f32,
) -> Response {
    let icon_size = if label.is_some() { 15.0 } else { 16.0 };
    let icon_galley = icon.map(|glyph| {
        ui.painter()
            .layout_no_wrap(glyph.to_owned(), body_font(icon_size), palette.secondary)
    });
    let label_galley = label.map(|text| {
        ui.painter()
            .layout_no_wrap(text.to_owned(), body_font(13.0), palette.text)
    });
    let badge_galley = badge.filter(|&count| count > 0).map(|count| {
        let badge_text = if count > 99 {
            "99+".to_owned()
        } else {
            count.to_string()
        };
        ui.painter()
            .layout_no_wrap(badge_text, semibold_font(11.0), Color32::WHITE)
    });
    let pad_x = if label.is_some() { 10.0 } else { 6.0 };
    let mut content_w = 0.0_f32;
    let mut parts = 0_u8;
    if let Some(galley) = &icon_galley {
        content_w += galley.size().x;
        parts += 1;
    }
    if let Some(galley) = &label_galley {
        if parts > 0 {
            content_w += 6.0;
        }
        content_w += galley.size().x;
        parts += 1;
    }
    let badge_w = badge_galley
        .as_ref()
        .map_or(0.0, |galley| (galley.size().x + 10.0).max(17.0));
    if badge_galley.is_some() {
        if parts > 0 {
            content_w += 6.0;
        }
        content_w += badge_w;
    }
    let width = if label.is_some() || badge_galley.is_some() {
        pad_x * 2.0 + content_w
    } else {
        (pad_x * 2.0 + content_w).max(min_height)
    };
    let (rect, response) = ui
        .push_id(id_salt, |ui| {
            let (_, rect) = ui.allocate_space(Vec2::new(width, min_height));
            let response = ui.interact(rect, ui.id(), Sense::click());
            (rect, response)
        })
        .inner;
    if ui.is_rect_visible(rect) {
        if (response.hovered() || response.is_pointer_button_down_on()) && ui.is_enabled() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(8), palette.surface_inset);
        }
        let mut x = rect.left() + (rect.width() - content_w) * 0.5;
        let mut drawn = false;
        if let Some(galley) = icon_galley {
            let pos = egui::pos2(x, rect.center().y - galley.size().y * 0.5);
            x += galley.size().x;
            ui.painter().galley(pos, galley, palette.secondary);
            drawn = true;
        }
        if let Some(galley) = label_galley {
            if drawn {
                x += 6.0;
            }
            let pos = egui::pos2(x, rect.center().y - galley.size().y * 0.5);
            x += galley.size().x;
            ui.painter().galley(pos, galley, palette.text);
            drawn = true;
        }
        if let Some(galley) = badge_galley {
            if drawn {
                x += 6.0;
            }
            paint_ghost_badge(ui, palette, x, rect.center().y, badge_w, galley);
        }
        if response.has_focus() {
            paint_focus_ring(ui, palette, rect, CornerRadius::same(8), StrokeKind::Inside);
        }
    }
    if ui.is_enabled() {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

/// 绘制中性轮廓按钮（待机“退出 Agent”、取消、关闭等）。
pub fn outline_button(
    ui: &mut egui::Ui,
    palette: Palette,
    icon: Option<&str>,
    label: &str,
    min_size: Vec2,
) -> Response {
    let text = match icon {
        Some(icon) => format!("{icon}  {label}"),
        None => label.to_owned(),
    };
    let response = ui
        .scope(|ui| {
            ui.spacing_mut().button_padding = Vec2::new(14.0, 6.0);
            ui.add(
                egui::Button::new(
                    RichText::new(text)
                        .font(semibold_font(13.0))
                        .color(palette.text),
                )
                .fill(palette.surface)
                .stroke(Stroke::new(1.0, palette.border_strong))
                .corner_radius(CornerRadius::same(8))
                .min_size(min_size),
            )
        })
        .inner;
    if response.has_focus() {
        paint_focus_ring(
            ui,
            palette,
            response.rect,
            CornerRadius::same(8),
            StrokeKind::Outside,
        );
    }
    if ui.is_enabled() {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

/// 绘制实心红危险主按钮（进行中“停止协助”、停止确认等）。
pub fn danger_button(
    ui: &mut egui::Ui,
    palette: Palette,
    icon: Option<&str>,
    label: &str,
    min_size: Vec2,
) -> Response {
    let (bg_fill, text_color) = danger_button_colors(palette);
    let text = match icon {
        Some(icon) => format!("{icon}  {label}"),
        None => label.to_owned(),
    };
    let response = ui
        .scope(|ui| {
            ui.spacing_mut().button_padding = Vec2::new(14.0, 6.0);
            let style = ui.style_mut();
            style.visuals.widgets.inactive.bg_fill = bg_fill;
            style.visuals.widgets.inactive.weak_bg_fill = bg_fill;
            style.visuals.widgets.inactive.bg_stroke = Stroke::NONE;
            style.visuals.widgets.hovered.bg_fill = bg_fill;
            style.visuals.widgets.hovered.weak_bg_fill = bg_fill;
            style.visuals.widgets.hovered.bg_stroke = Stroke::NONE;
            style.visuals.widgets.active.bg_fill = bg_fill;
            style.visuals.widgets.active.weak_bg_fill = bg_fill;
            style.visuals.widgets.active.bg_stroke = Stroke::NONE;
            ui.add(
                egui::Button::new(
                    RichText::new(text)
                        .font(semibold_font(13.0))
                        .color(text_color),
                )
                .corner_radius(CornerRadius::same(8))
                .min_size(min_size),
            )
        })
        .inner;
    if response.has_focus() {
        paint_focus_ring(
            ui,
            palette,
            response.rect,
            CornerRadius::same(8),
            StrokeKind::Outside,
        );
    }
    if ui.is_enabled() {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

/// 绘制琥珀色警示确认按钮（完全控制二次确认）。
pub fn warning_button(
    ui: &mut egui::Ui,
    palette: Palette,
    label: &str,
    min_size: Vec2,
) -> Response {
    let (bg_fill, text_color) = warning_button_colors(palette);
    let response = ui
        .scope(|ui| {
            ui.spacing_mut().button_padding = Vec2::new(14.0, 6.0);
            let style = ui.style_mut();
            style.visuals.widgets.inactive.bg_fill = bg_fill;
            style.visuals.widgets.inactive.weak_bg_fill = bg_fill;
            style.visuals.widgets.inactive.bg_stroke = Stroke::NONE;
            style.visuals.widgets.hovered.bg_fill = bg_fill;
            style.visuals.widgets.hovered.weak_bg_fill = bg_fill;
            style.visuals.widgets.hovered.bg_stroke = Stroke::NONE;
            style.visuals.widgets.active.bg_fill = bg_fill;
            style.visuals.widgets.active.weak_bg_fill = bg_fill;
            style.visuals.widgets.active.bg_stroke = Stroke::NONE;
            ui.add(
                egui::Button::new(
                    RichText::new(label)
                        .font(semibold_font(13.0))
                        .color(text_color),
                )
                .corner_radius(CornerRadius::same(8))
                .min_size(min_size),
            )
        })
        .inner;
    if response.has_focus() {
        paint_focus_ring(
            ui,
            palette,
            response.rect,
            CornerRadius::same(8),
            StrokeKind::Outside,
        );
    }
    if ui.is_enabled() {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

/// 构造三个弹窗共用的统一外框。
pub fn modal_frame(palette: Palette) -> Frame {
    Frame::new()
        .fill(palette.surface)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::symmetric(18, 16))
        .shadow(palette.modal_shadow())
}

/// 构造带统一遮罩和外框的模态对话框。
#[must_use]
pub fn modal(id: &str, palette: Palette) -> Modal {
    Modal::new(egui::Id::new(id))
        .backdrop_color(palette.scrim())
        .frame(modal_frame(palette))
}

/// 绘制权限单选卡片；选中时使用语义浅底与加粗描边，右侧展示勾选图标。
pub fn radio_card(
    ui: &mut egui::Ui,
    palette: Palette,
    id_salt: &str,
    selected: bool,
    tone: Tone,
    icon: &str,
    label: &str,
) -> Response {
    let (soft_fill, accent_fg, accent_border) = tone.colors(palette);
    let fill = if selected { soft_fill } else { palette.surface };
    let stroke = if selected {
        Stroke::new(1.5, accent_border)
    } else {
        Stroke::new(1.0, palette.border_strong)
    };
    let text_color = if selected { accent_fg } else { palette.text };
    let icon_color = if selected {
        accent_fg
    } else {
        palette.secondary
    };

    let mut prepared = Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 10))
        .begin(ui);
    prepared
        .content_ui
        .set_width(prepared.content_ui.available_width());
    prepared.content_ui.spacing_mut().interact_size.y = 0.0;
    prepared.content_ui.horizontal(|ui| {
        ui.set_min_height(24.0);
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.add(
            egui::Label::new(RichText::new(icon).font(body_font(16.0)).color(icon_color))
                .selectable(false),
        );
        ui.add(
            egui::Label::new(
                RichText::new(label)
                    .font(semibold_font(13.0))
                    .color(text_color),
            )
            .truncate()
            .selectable(false),
        );
        if selected {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(icons::CHECK)
                            .font(body_font(14.0))
                            .color(accent_fg),
                    )
                    .selectable(false),
                );
            });
        }
    });
    let space = prepared.allocate_space(ui);
    let response = ui.interact(space.rect, ui.make_persistent_id(id_salt), Sense::click());
    if response.hovered() && !selected && ui.is_enabled() {
        prepared.frame.fill = palette.surface_inset;
    }
    prepared.paint(ui);
    if response.has_focus() {
        paint_focus_ring(
            ui,
            palette,
            space.rect,
            CornerRadius::same(10),
            StrokeKind::Inside,
        );
    }
    if ui.is_enabled() {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

/// 绘制分段切换控件，返回是否发生了切换。
pub fn segmented<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    palette: Palette,
    id_salt: &str,
    options: &[(T, String)],
    selected: &mut T,
    text_size: f32,
) -> Option<T> {
    let mut clicked_value = None;
    ui.push_id(id_salt, |ui| {
        Frame::new()
            .fill(palette.surface_inset)
            .stroke(Stroke::new(1.0, palette.border))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(Margin::same(3))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    let count = options.len().max(1);
                    let count_f32 = f32::from(u16::try_from(count).unwrap_or(u16::MAX));
                    let gaps_f32 = f32::from(u16::try_from(count.saturating_sub(1)).unwrap_or(0));
                    let total_gaps = gaps_f32 * 3.0;
                    let segment_width = ((ui.available_width() - total_gaps) / count_f32).max(40.0);
                    for (index, (value, label)) in options.iter().enumerate() {
                        let is_selected = *selected == *value;
                        let (rect, response) = ui
                            .push_id((id_salt, index), |ui| {
                                let (_, rect) = ui.allocate_space(Vec2::new(segment_width, 28.0));
                                let response = ui.interact(rect, ui.id(), Sense::click());
                                (rect, response)
                            })
                            .inner;
                        let response = response.on_hover_cursor(CursorIcon::PointingHand);
                        if is_selected {
                            ui.painter().rect(
                                rect,
                                CornerRadius::same(7),
                                palette.surface,
                                Stroke::new(1.0, palette.border),
                                StrokeKind::Inside,
                            );
                        } else if response.hovered() {
                            ui.painter().rect_filled(
                                rect,
                                CornerRadius::same(7),
                                palette.border.gamma_multiply(0.45),
                            );
                        }
                        let font = if is_selected {
                            semibold_font(text_size)
                        } else {
                            body_font(text_size)
                        };
                        let color = if is_selected {
                            palette.text
                        } else {
                            palette.secondary
                        };
                        ui.painter()
                            .text(rect.center(), Align2::CENTER_CENTER, label, font, color);
                        if response.has_focus() {
                            paint_focus_ring(
                                ui,
                                palette,
                                rect,
                                CornerRadius::same(7),
                                StrokeKind::Inside,
                            );
                        }
                        if response.clicked() {
                            clicked_value = Some(*value);
                        }
                    }
                });
            });
    });
    if let Some(next) = clicked_value {
        *selected = next;
    }
    clicked_value
}

/// 绘制 2px 进度轨道；执行中展示平滑滑动指示条。
#[allow(clippy::cast_possible_truncation)]
pub fn progress_track(ui: &mut egui::Ui, palette: Palette, active: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 2.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(1), palette.border);
    if active && rect.width() > 4.0 {
        let time = ui.input(|input| input.time);
        let phase = (time / 1.4).fract() as f32;
        let bar_width = 64.0_f32.min(rect.width() * 0.35);
        let start = rect.left() - bar_width + phase * (rect.width() + bar_width);
        let clipped_left = start.max(rect.left());
        let clipped_right = (start + bar_width).min(rect.right());
        if clipped_right > clipped_left {
            let bar = egui::Rect::from_min_max(
                egui::pos2(clipped_left, rect.top()),
                egui::pos2(clipped_right, rect.bottom()),
            );
            ui.painter()
                .rect_filled(bar, CornerRadius::same(1), palette.accent);
        }
        if ui.is_rect_visible(rect) && !ui.input(|i| i.viewport().minimized.unwrap_or(false)) {
            ui.ctx().request_repaint_after(Duration::from_millis(80));
        }
    }
}

/// 按分组连字符拆分控制码，`'-'` 与数字共用同字号等宽字体并居中对齐，仅用三级色弱化，避免基线下沉成下划线观感。
#[must_use]
pub fn grouped_code_layout_job(
    code: &str,
    size: f32,
    digit_color: Color32,
    sep_color: Color32,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    let digit_format = egui::TextFormat {
        font_id: code_font(size),
        color: digit_color,
        valign: Align::Center,
        ..Default::default()
    };
    let sep_format = egui::TextFormat {
        font_id: code_font(size),
        color: sep_color,
        valign: Align::Center,
        ..Default::default()
    };
    let mut start = 0;
    for (index, ch) in code.char_indices() {
        if ch == '-' {
            if index > start {
                job.append(&code[start..index], 0.0, digit_format.clone());
            }
            job.append("-", 0.5, sep_format.clone());
            start = index + ch.len_utf8();
        }
    }
    if start < code.len() {
        let leading = if start > 0 { 0.5 } else { 0.0 };
        job.append(&code[start..], leading, digit_format);
    }
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_accent_focus_ring(shapes: &[egui::epaint::ClippedShape], palette: Palette) -> bool {
        shapes.iter().any(|clipped| match &clipped.shape {
            egui::Shape::Rect(rect) => {
                rect.stroke.color == palette.accent && (rect.stroke.width - 2.0).abs() < 0.01
            }
            _ => false,
        })
    }

    fn first_segmented_focus_id(
        palette: Palette,
        viewport: egui::Rect,
        options: &[(u8, String)],
        extra_siblings: bool,
    ) -> egui::Id {
        let seg_ctx = egui::Context::default();
        crate::configure_fonts(&seg_ctx);
        crate::appearance::install_style(&seg_ctx);
        let render_seg = |events: Vec<egui::Event>| {
            let _ = seg_ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(viewport),
                    events,
                    ..Default::default()
                },
                |ui| {
                    if extra_siblings {
                        ui.horizontal(|ui| {
                            ui.label("conditional-before-seg-1");
                            ui.label("conditional-before-seg-2");
                        });
                    }
                    let mut selected = 0_u8;
                    let _ = segmented(ui, palette, "stable-seg", options, &mut selected, 13.0);
                },
            );
        };
        render_seg(Vec::new());
        render_seg(vec![egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: Some(egui::Key::Tab),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        render_seg(Vec::new());
        seg_ctx
            .memory(egui::Memory::focused)
            .expect("Tab should focus first segmented option")
    }

    #[test]
    fn ghost_button_and_segmented_keep_stable_ids_across_conditional_siblings() {
        let ctx = egui::Context::default();
        crate::configure_fonts(&ctx);
        crate::appearance::install_style(&ctx);
        let palette = Palette::for_theme(egui::Theme::Light);
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(420.0, 260.0));
        let options = vec![(0_u8, "First".to_owned()), (1_u8, "Second".to_owned())];

        let render_ghosts = |extra_siblings: bool| {
            let mut ghost_id = None;
            let mut rtl_ghost_id = None;
            let mut rtl_ghost_rect = None;
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(viewport),
                    ..Default::default()
                },
                |ui| {
                    if extra_siblings {
                        ui.horizontal(|ui| {
                            ui.label("conditional-1");
                            let _ = ui.button("conditional-2");
                        });
                    }
                    ghost_id = Some(
                        ghost_button(
                            ui,
                            palette,
                            "stable-ghost",
                            Some(icons::INFO),
                            Some("Details"),
                            None,
                            32.0,
                        )
                        .id,
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let resp = ghost_button(
                            ui,
                            palette,
                            "stable-rtl-ghost",
                            Some(icons::X),
                            None,
                            None,
                            28.0,
                        );
                        rtl_ghost_id = Some(resp.id);
                        rtl_ghost_rect = Some(resp.rect);
                    });
                },
            );
            (
                ghost_id.unwrap(),
                rtl_ghost_id.unwrap(),
                rtl_ghost_rect.unwrap(),
            )
        };

        let (ghost_a, rtl_a, rtl_rect_a) = render_ghosts(false);
        let (ghost_b, rtl_b, rtl_rect_b) = render_ghosts(true);
        let seg_a = first_segmented_focus_id(palette, viewport, &options, false);
        let seg_b = first_segmented_focus_id(palette, viewport, &options, true);
        assert_eq!(ghost_a, ghost_b);
        assert_eq!(rtl_a, rtl_b);
        assert_ne!(ghost_a, rtl_a);
        assert_eq!(seg_a, seg_b);
        assert!(
            rtl_rect_a.right() <= viewport.right() + 0.5 && rtl_rect_a.left() > 300.0,
            "RTL ghost button should stay anchored on the right edge: {rtl_rect_a:?}"
        );
        assert!(
            rtl_rect_b.right() <= viewport.right() + 0.5 && rtl_rect_b.left() > 300.0,
            "RTL ghost button should stay anchored on the right edge: {rtl_rect_b:?}"
        );
    }

    fn render_focusable_control(ui: &mut egui::Ui, palette: Palette, control: &str) -> egui::Id {
        match control {
            "ghost" => {
                ghost_button(
                    ui,
                    palette,
                    "focus-ghost",
                    Some(icons::COPY),
                    Some("Copy"),
                    None,
                    32.0,
                )
                .id
            }
            "soft" => soft_button(ui, palette, Some(icons::COPY), "Copy", 34.0).id,
            "outline" => outline_button(ui, palette, None, "Close", Vec2::new(80.0, 32.0)).id,
            "danger" => danger_button(ui, palette, None, "Stop", Vec2::new(96.0, 34.0)).id,
            "warning" => warning_button(ui, palette, "Confirm", Vec2::new(80.0, 30.0)).id,
            "radio" => {
                radio_card(
                    ui,
                    palette,
                    "focus-radio",
                    true,
                    Tone::Accent,
                    icons::LIST_CHECKS,
                    "Step-by-step",
                )
                .id
            }
            "list_row" => {
                list_row(
                    ui,
                    palette,
                    "focus-list-row",
                    Margin::symmetric(8, 6),
                    |ui| {
                        ui.label("Row");
                    },
                )
                .id
            }
            "card_row" => {
                card_row(
                    ui,
                    palette,
                    "focus-card-row",
                    Margin::symmetric(10, 8),
                    |ui| {
                        ui.label("Card");
                    },
                )
                .id
            }
            "segmented" => {
                let mut selected = 0_u8;
                let options = vec![(0_u8, "One".to_owned()), (1_u8, "Two".to_owned())];
                let _ = segmented(ui, palette, "focus-seg", &options, &mut selected, 13.0);
                egui::Id::NULL
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn custom_and_action_controls_draw_visible_accent_focus_ring_when_focused() {
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(420.0, 260.0));
        let controls = [
            "ghost",
            "soft",
            "outline",
            "danger",
            "warning",
            "radio",
            "list_row",
            "card_row",
            "segmented",
        ];
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let palette = Palette::for_theme(theme);
            for control in controls {
                let ctx = egui::Context::default();
                crate::configure_fonts(&ctx);
                crate::appearance::install_style(&ctx);
                ctx.set_theme(match theme {
                    egui::Theme::Light => egui::ThemePreference::Light,
                    egui::Theme::Dark => egui::ThemePreference::Dark,
                });
                let render_once = |focus_id: Option<egui::Id>, events: Vec<egui::Event>| {
                    if let Some(id) = focus_id {
                        ctx.memory_mut(|memory| memory.request_focus(id));
                    }
                    let mut rendered_id = None;
                    let output = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(viewport),
                            events,
                            ..Default::default()
                        },
                        |ui| {
                            let id = render_focusable_control(ui, palette, control);
                            if id != egui::Id::NULL {
                                rendered_id = Some(id);
                            }
                        },
                    );
                    (output, rendered_id)
                };

                if control == "segmented" {
                    let _ = render_once(None, Vec::new());
                    let (tab_output, _) = render_once(
                        None,
                        vec![egui::Event::Key {
                            key: egui::Key::Tab,
                            physical_key: Some(egui::Key::Tab),
                            pressed: true,
                            repeat: false,
                            modifiers: egui::Modifiers::NONE,
                        }],
                    );
                    let (focused_output, _) = render_once(None, Vec::new());
                    assert!(
                        has_accent_focus_ring(&tab_output.shapes, palette)
                            || has_accent_focus_ring(&focused_output.shapes, palette),
                        "{theme:?} segmented should paint 2px accent focus ring on keyboard Tab"
                    );
                } else {
                    let (_, rendered_id) = render_once(None, Vec::new());
                    let focus_id = rendered_id.expect("control should expose widget id");
                    let (output, _) = render_once(Some(focus_id), Vec::new());
                    assert!(
                        has_accent_focus_ring(&output.shapes, palette),
                        "{theme:?} {control} should paint 2px accent focus ring when focused"
                    );
                }
            }
        }
    }

    #[test]
    fn grouped_code_layout_job_keeps_hyphen_centered_with_digits() {
        let palette = Palette::for_theme(egui::Theme::Dark);
        let job = grouped_code_layout_job("2PY-WPS-V9K", 34.0, palette.text, palette.tertiary);
        assert_eq!(job.text, "2PY-WPS-V9K");
        assert_eq!(job.sections.len(), 5);
        for section in &job.sections {
            assert_eq!(section.format.font_id, code_font(34.0));
            assert_eq!(section.format.valign, Align::Center);
        }
        assert_eq!(job.sections[1].format.color, palette.tertiary);
        assert_eq!(job.sections[3].format.color, palette.tertiary);
    }
}
