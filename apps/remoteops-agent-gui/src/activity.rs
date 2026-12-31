//! Bounded activity view driven exclusively by actual task events.
use crate::{
    appearance::Palette,
    egui,
    ui_kit::{self, Tone},
};
use egui_phosphor::regular as icons;
use remoteops_agent::{AgentEvent, AgentOperationState};
use remoteops_domain::RequestId;
use remoteops_i18n::Language;
use std::collections::{BTreeSet, VecDeque};

const SUMMARY_CAPACITY: usize = 64;
const RECENT_TERMINAL_COUNT: usize = 16;
#[derive(Clone, Debug)]
pub struct Summary {
    pub text: String,
    pub repetitions: u64,
    // 串口累计记录使用生产方稳定标识；普通摘要不按此字段合并。
    record_id: Option<u64>,
    pub terminal: Option<AgentOperationState>,
}
#[derive(Default)]
pub struct ActivityModel {
    connected: bool,
    ran: bool,
    running: BTreeSet<RequestId>,
    completed: BTreeSet<RequestId>,
    summaries: VecDeque<Summary>,
}
impl ActivityModel {
    pub fn disconnect(&mut self) {
        self.connected = false;
        self.ran = false;
        self.completed.extend(self.running.iter().copied());
        self.running.clear();
        self.summaries.clear();
    }
    #[must_use]
    pub fn running_count(&self) -> usize {
        self.running.len()
    }
    #[must_use]
    pub fn summaries(&self) -> &VecDeque<Summary> {
        &self.summaries
    }
    pub fn observe(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::ControllerCountChanged { active_connections } => {
                if *active_connections == 0 {
                    self.disconnect();
                } else {
                    self.connected = true;
                }
            }
            AgentEvent::Connecting
            | AgentEvent::Reconnecting { .. }
            | AgentEvent::Stopped
            | AgentEvent::Failed { .. } => self.disconnect(),
            AgentEvent::OperationStateChanged { request_id, state } if self.connected => {
                if *state == AgentOperationState::Running {
                    if !self.completed.contains(request_id) {
                        self.running.insert(*request_id);
                        self.ran = true;
                    }
                } else {
                    self.running.remove(request_id);
                    if self.completed.insert(*request_id) {
                        self.push("", Some(*state));
                    }
                    while self.completed.len() > 1024 {
                        self.completed.pop_first();
                    }
                }
            }
            AgentEvent::OperationLog(log) if self.connected && log.repetition.is_none() => {
                self.push(&log.message, None);
            }
            AgentEvent::OperationOutputUpdate {
                text, repetition, ..
            } if self.connected => {
                self.push_repetition(text, None, Some(*repetition));
            }
            _ => {}
        }
    }
    fn push(&mut self, text: &str, terminal: Option<AgentOperationState>) {
        self.push_repetition(text, terminal, None);
    }
    fn push_repetition(
        &mut self,
        text: &str,
        terminal: Option<AgentOperationState>,
        repetition: Option<remoteops_agent::AgentOutputRepetition>,
    ) {
        // 正文来自结构化输出更新，与计数分开保存，避免解析已格式化日志。
        let text: String = text.chars().take(180).collect();
        if let Some(repetition) = repetition
            && let Some(existing) = self
                .summaries
                .iter_mut()
                .find(|summary| summary.record_id == Some(repetition.record_id))
        {
            existing.text = text;
            existing.repetitions = repetition.total;
            return;
        }
        if repetition.is_none()
            && let Some(last) = self.summaries.back_mut()
            && last.record_id.is_none()
            && last.text == text
            && last.terminal == terminal
        {
            last.repetitions = last.repetitions.saturating_add(1);
            return;
        }
        if self.summaries.len() == SUMMARY_CAPACITY {
            // 保留最近的终态；更旧的结果与普通输出按时间淘汰，避免历史结果挤掉新输出。
            let terminal_count = self
                .summaries
                .iter()
                .filter(|summary| summary.terminal.is_some())
                .count();
            let can_evict_terminal =
                terminal_count + usize::from(terminal.is_some()) > RECENT_TERMINAL_COUNT;
            let i = self
                .summaries
                .iter()
                .position(|summary| summary.terminal.is_none() || can_evict_terminal)
                .unwrap_or(0);
            self.summaries.remove(i);
        }
        self.summaries.push_back(Summary {
            text,
            terminal,
            repetitions: repetition.map_or(1, |value| value.total),
            record_id: repetition.map(|value| value.record_id),
        });
    }
    pub fn render(&self, ui: &mut egui::Ui, language: Language) {
        self.render_with_max_height(ui, language, None);
    }

    /// 渲染活动卡片；传入 `max_card_height` 时按剩余空间精确限制卡片与滚动视口高度，
    /// 避免紧凑窗口下挤占下方控制码横条或底部托盘。
    pub(crate) fn render_with_max_height(
        &self,
        ui: &mut egui::Ui,
        language: Language,
        max_card_height: Option<f32>,
    ) {
        let colors = Palette::current(ui.ctx());
        let zh = language == Language::ZhCn;
        let active = !self.running.is_empty();
        let waiting = !active && self.connected && self.ran;
        let time = ui.input(|i| i.time);
        let dots = if time.fract() < 0.5 { "." } else { "…" };
        let title = if active {
            if zh { "执行中" } else { "Executing" }
        } else if waiting {
            if zh {
                "等待下一步"
            } else {
                "Waiting for next step"
            }
        } else if zh {
            "活动"
        } else {
            "Activity"
        };
        let (tile_tone, tile_icon) = if active {
            (Tone::Accent, icons::SPINNER_GAP)
        } else if waiting {
            (Tone::Neutral, icons::CLOCK)
        } else {
            (Tone::Neutral, icons::LIST_BULLETS)
        };
        let compact_card = max_card_height.is_some_and(|limit| limit < 156.0);
        let margin_y = if compact_card { 7 } else { 10 };
        let tile_size = if compact_card { 24.0 } else { 28.0 };
        let icon_size = if compact_card { 14.0 } else { 15.0 };
        let header_gap = if compact_card { 6.0 } else { 8.0 };
        let track_gap = if compact_card { 4.0 } else { 6.0 };
        let chrome_height =
            f32::from(margin_y) * 2.0 + tile_size + header_gap + 2.0 + track_gap + 4.0;
        // 卡片外框画在默认渲染函数内部，避免定制产品替换 Activity 扩展区时出现双重边框。
        let scroll_height = match max_card_height {
            Some(limit) => (limit - chrome_height).clamp(24.0, 224.0),
            None => (ui.available_height() - 108.0).clamp(40.0, 224.0),
        };
        ui_kit::card_frame(colors)
            .inner_margin(egui::Margin::symmetric(12, margin_y))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().interact_size.y = 0.0;
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui_kit::icon_tile(ui, colors, tile_tone, tile_icon, tile_size, icon_size);
                    ui.label(
                        egui::RichText::new(format!("{title}{}", if waiting { dots } else { "" }))
                            .font(ui_kit::semibold_font(14.0))
                            .color(colors.text),
                    );
                    if active {
                        ui_kit::pill(
                            ui,
                            colors,
                            Tone::Accent,
                            None,
                            &self.running.len().to_string(),
                            11.0,
                        );
                    }
                });
                ui.add_space(header_gap);
                ui_kit::progress_track(ui, colors, active);
                ui.add_space(track_gap);
                egui::ScrollArea::vertical()
                    .id_salt("product-activity")
                    .max_height(scroll_height)
                    .min_scrolled_height(scroll_height.min(56.0))
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        let total_rows = self.summaries.len();
                        for (index, row) in self.summaries.iter().enumerate() {
                            render_activity_row(ui, colors, row, zh, index + 1 == total_rows);
                        }
                    });
            });
        if (active || waiting)
            && ui.is_rect_visible(ui.min_rect())
            && !ui.input(|i| i.viewport().minimized.unwrap_or(false))
        {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(if active {
                    80
                } else {
                    500
                }));
        }
    }
}
fn render_activity_row(ui: &mut egui::Ui, colors: Palette, row: &Summary, zh: bool, is_last: bool) {
    let text = row
        .terminal
        .map_or(row.text.as_str(), |state| terminal_text(state, zh));
    let (row_color, row_icon) = match row.terminal {
        Some(AgentOperationState::Succeeded) => (
            colors.success_text,
            Some((icons::CHECK_CIRCLE, colors.success)),
        ),
        Some(AgentOperationState::Failed) => (
            colors.danger_text,
            Some((icons::X_CIRCLE, colors.danger_text)),
        ),
        Some(AgentOperationState::Cancelled | AgentOperationState::Interrupted) => (
            colors.warning_text,
            Some((icons::WARNING, colors.warning_text)),
        ),
        Some(AgentOperationState::Running) => (
            colors.accent_text,
            Some((icons::ARROW_CLOCKWISE, colors.accent)),
        ),
        None => (colors.text, None),
    };
    let fill = if is_last {
        colors.surface_inset
    } else {
        egui::Color32::TRANSPARENT
    };
    egui::Frame::new()
        .fill(fill)
        .corner_radius(egui::CornerRadius::same(7))
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            // 计数先占右侧空间，长正文省略时仍可看到总次数。
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 20.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if row.repetitions > 1 {
                        egui::Frame::new()
                            .fill(colors.surface_inset)
                            .stroke(egui::Stroke::new(1.0, colors.border))
                            .corner_radius(egui::CornerRadius::same(6))
                            .inner_margin(egui::Margin::symmetric(6, 1))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(format!("×{}", row.repetitions))
                                        .font(ui_kit::code_font(11.0))
                                        .color(colors.secondary),
                                );
                            });
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if let Some((icon, color)) = row_icon {
                            ui.label(
                                egui::RichText::new(icon)
                                    .font(ui_kit::body_font(14.0))
                                    .color(color),
                            );
                        } else {
                            let (dot_rect, _) = ui
                                .allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                            ui.painter()
                                .circle_filled(dot_rect.center(), 2.5, colors.tertiary);
                        }
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(text)
                                    .font(ui_kit::body_font(13.0))
                                    .color(row_color),
                            )
                            .truncate(),
                        );
                    });
                },
            );
        });
}

fn terminal_text(state: AgentOperationState, zh: bool) -> &'static str {
    match (state, zh) {
        (AgentOperationState::Succeeded, true) => "执行成功",
        (AgentOperationState::Succeeded, false) => "Succeeded",
        (AgentOperationState::Failed, true) => "执行失败",
        (AgentOperationState::Failed, false) => "Failed",
        (AgentOperationState::Cancelled, true) => "已取消",
        (AgentOperationState::Cancelled, false) => "Cancelled",
        (AgentOperationState::Interrupted, true) => "已中断",
        (AgentOperationState::Interrupted, false) => "Interrupted",
        (AgentOperationState::Running, true) => "执行中",
        (AgentOperationState::Running, false) => "Running",
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn serial_update(model: &mut ActivityModel, id: u64, text: &str, total: u64) {
        let request_id = RequestId::new();
        let repetition = remoteops_agent::AgentOutputRepetition {
            record_id: id,
            total,
        };
        // 真实生产方同时发送日志与结构化更新，摘要只能计一条。
        model.observe(&AgentEvent::OperationLog(
            remoteops_agent::AgentOperationLog {
                request_id: Some(request_id),
                occurred_at: chrono::Utc::now(),
                level: remoteops_agent::AgentLogLevel::Info,
                message: if total > 1 {
                    format!("{text} × {total}")
                } else {
                    text.to_owned()
                },
                repetition: Some(repetition),
            },
        ));
        model.observe(&AgentEvent::OperationOutputUpdate {
            request_id,
            text: text.to_owned(),
            repetition,
        });
    }

    #[test]
    fn serial_summary_uses_cumulative_counts_without_adding_rows() {
        let mut model = ActivityModel::default();
        model.observe(&AgentEvent::ControllerCountChanged {
            active_connections: 1,
        });
        for total in [1, 128, 10_000] {
            serial_update(&mut model, 1, "重复消息", total);
            assert_eq!(model.summaries.len(), 1);
            assert_eq!(model.summaries[0].text, "重复消息");
            assert_eq!(model.summaries[0].repetitions, total);
        }
        serial_update(&mut model, 2, "其他消息", 1);
        serial_update(&mut model, 3, "重复消息", 1);
        assert_eq!(model.summaries.len(), 3);
        assert_eq!(model.summaries[2].repetitions, 1);
    }

    #[test]
    fn serial_summary_keeps_count_after_truncation_and_missing_first_update() {
        let mut model = ActivityModel::default();
        model.observe(&AgentEvent::ControllerCountChanged {
            active_connections: 1,
        });
        serial_update(&mut model, 9, &"界".repeat(200), 10_000);
        assert_eq!(model.summaries.len(), 1);
        assert_eq!(model.summaries[0].text.chars().count(), 180);
        assert_eq!(model.summaries[0].repetitions, 10_000);
        // 即使正文相同，另一个资源或来源产生的新稳定标识仍是新记录。
        serial_update(&mut model, 10, &"界".repeat(200), 1);
        assert_eq!(model.summaries.len(), 2);
        model.disconnect();
        model.observe(&AgentEvent::ControllerCountChanged {
            active_connections: 1,
        });
        serial_update(&mut model, 11, "new epoch", 1);
        assert_eq!(model.summaries.len(), 1);
        assert_eq!(model.summaries[0].record_id, Some(11));
    }

    #[test]
    fn concurrent_terminal_and_disconnect() {
        let mut model = ActivityModel::default();
        model.observe(&AgentEvent::ControllerCountChanged {
            active_connections: 1,
        });
        let first = RequestId::new();
        let second = RequestId::new();
        for id in [first, second] {
            model.observe(&AgentEvent::OperationStateChanged {
                request_id: id,
                state: AgentOperationState::Running,
            });
        }
        model.observe(&AgentEvent::OperationStateChanged {
            request_id: first,
            state: AgentOperationState::Cancelled,
        });
        assert_eq!(model.running_count(), 1);
        model.observe(&AgentEvent::OperationStateChanged {
            request_id: first,
            state: AgentOperationState::Running,
        });
        assert_eq!(model.running_count(), 1);
        model.disconnect();
        model.observe(&AgentEvent::OperationStateChanged {
            request_id: second,
            state: AgentOperationState::Running,
        });
        assert_eq!(model.running_count(), 0);
    }
    #[test]
    fn long_session_keeps_new_output_and_recent_results() {
        let mut model = ActivityModel::default();
        model.observe(&AgentEvent::ControllerCountChanged {
            active_connections: 1,
        });
        let outcomes = [
            AgentOperationState::Succeeded,
            AgentOperationState::Failed,
            AgentOperationState::Cancelled,
            AgentOperationState::Interrupted,
        ];
        let mut expected_results = Vec::new();
        for index in 0..64 {
            let request_id = RequestId::new();
            model.observe(&AgentEvent::OperationStateChanged {
                request_id,
                state: AgentOperationState::Running,
            });
            model.observe(&AgentEvent::OperationLog(
                remoteops_agent::AgentOperationLog {
                    repetition: None,
                    request_id: Some(request_id),
                    occurred_at: chrono::Utc::now(),
                    level: remoteops_agent::AgentLogLevel::Running,
                    message: format!("任务 {index} 正在执行"),
                },
            ));
            let outcome = outcomes[index % outcomes.len()];
            expected_results.push(outcome);
            model.observe(&AgentEvent::OperationStateChanged {
                request_id,
                state: outcome,
            });
        }
        assert_eq!(model.running_count(), 0);
        assert_eq!(model.summaries().len(), 64);

        let next_request = RequestId::new();
        model.observe(&AgentEvent::OperationStateChanged {
            request_id: next_request,
            state: AgentOperationState::Running,
        });
        for index in 0..256 {
            let message = format!("新任务输出 {index}");
            model.observe(&AgentEvent::OperationLog(
                remoteops_agent::AgentOperationLog {
                    repetition: None,
                    request_id: Some(next_request),
                    occurred_at: chrono::Utc::now(),
                    level: remoteops_agent::AgentLogLevel::Running,
                    message: message.clone(),
                },
            ));
            assert_eq!(model.summaries().back().unwrap().text, message);
            assert_eq!(model.summaries().len(), 64);
        }
        assert_eq!(model.running_count(), 1);
        let retained_results: Vec<_> = model
            .summaries()
            .iter()
            .filter_map(|summary| summary.terminal)
            .collect();
        assert_eq!(retained_results, expected_results[48..]);
    }

    #[test]
    fn bounded_unicode_and_terminal_priority() {
        let mut model = ActivityModel::default();
        model.push("", Some(AgentOperationState::Succeeded));
        for i in 0..100 {
            model.push(&format!("{i}{}", "界".repeat(300)), None);
        }
        model.push("duplicate", None);
        model.push("duplicate", None);
        assert_eq!(model.summaries.len(), 64);
        assert!(model.summaries.iter().any(|s| s.terminal.is_some()));
        assert!(
            model
                .summaries
                .iter()
                .all(|s| s.text.chars().count() <= 180)
        );
        assert_eq!(model.summaries.back().unwrap().repetitions, 2);
    }
}
