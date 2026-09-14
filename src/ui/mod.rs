use eframe::egui::{self, Color32, CornerRadius, FontId, RichText, Sense, Stroke};
pub(crate) mod diagnostics;
mod input;
mod references;
pub(crate) mod rich_text;
mod status;

use crate::coach::{
    controller::{Generation, GenerationPhase, Stage, View},
    preferences::AgentPreferences,
    provider::ModelOption,
};

const BASE: Color32 = Color32::from_rgb(18, 20, 27);
const SURFACE: Color32 = Color32::from_rgb(26, 29, 38);
const LINE: Color32 = Color32::from_rgb(43, 47, 59);
const TEXT: Color32 = Color32::from_rgb(218, 222, 232);
const MUTED: Color32 = Color32::from_rgb(120, 131, 151);
const ACCENT: Color32 = Color32::from_rgb(150, 172, 244);

pub(crate) fn chinese_font_paths() -> Vec<std::path::PathBuf> {
    let Some(windows) = std::env::var_os("WINDIR").or_else(|| std::env::var_os("SystemRoot"))
    else {
        return Vec::new();
    };
    let directory = std::path::PathBuf::from(windows).join("Fonts");
    ["msyh.ttf", "msyh.ttc", "simhei.ttf"]
        .into_iter()
        .map(|name| directory.join(name))
        .collect()
}

pub enum Action {
    None,
    Guide,
    QuickAnswer,
    Continue,
    Send,
    Retry,
    Cancel,
    Configure(AgentPreferences),
}

pub struct SettingsUi {
    pub open: bool,
    pub draft: AgentPreferences,
    pub models: Vec<ModelOption>,
    error: Option<String>,
    pending_revision: Option<u64>,
    observed_revision: u64,
}

impl SettingsUi {
    pub fn new(draft: AgentPreferences, models: Vec<ModelOption>, error: Option<String>) -> Self {
        Self {
            open: false,
            draft,
            models,
            error,
            pending_revision: None,
            observed_revision: 0,
        }
    }

    pub fn delivery_failed(&mut self) {
        self.pending_revision = None;
        self.error = Some("设置暂未保存".into());
    }

    fn synchronize(&mut self, view: &View) {
        if view.settings_revision > self.observed_revision {
            self.observed_revision = view.settings_revision;
            self.draft = view.agent_preferences.clone();
            self.error = view.settings_error.clone();
            self.pending_revision = None;
        }
    }
}

pub fn configure(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.text_styles.extend([
        (egui::TextStyle::Body, FontId::proportional(12.5)),
        (egui::TextStyle::Button, FontId::proportional(12.0)),
        (egui::TextStyle::Small, FontId::proportional(10.5)),
        (egui::TextStyle::Heading, FontId::proportional(14.0)),
        (egui::TextStyle::Monospace, FontId::monospace(11.5)),
    ]);
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 6.0);
    style.visuals.override_text_color = Some(TEXT);
    style.visuals.panel_fill = BASE;
    style.visuals.window_fill = BASE;
    style.visuals.extreme_bg_color = SURFACE;
    style.visuals.faint_bg_color = SURFACE;
    style.visuals.selection.bg_fill = Color32::from_rgb(57, 70, 107);
    style.visuals.selection.stroke = Stroke::new(1.0_f32, TEXT);
    style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
    style.visuals.widgets.inactive.bg_fill = SURFACE;
    style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, LINE);
    style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(38, 43, 57);
    style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.55));
    style.visuals.widgets.active.bg_fill = Color32::from_rgb(43, 51, 76);
    style.visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    ctx.set_style(style);
}

pub fn draw(
    ctx: &egui::Context,
    view: &View,
    input: &mut String,
    busy: bool,
    ready: bool,
    settings: &mut SettingsUi,
    rich: &rich_text::Renderer,
) -> Action {
    let mut action = Action::None;
    let settings_was_open = settings.open;
    settings.synchronize(view);
    egui::TopBottomPanel::top("header")
        .frame(
            egui::Frame::new()
                .fill(BASE)
                .inner_margin(egui::Margin::symmetric(16, 12)),
        )
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 38.0).max(94.0);
                let (rect, drag) = ui.allocate_exact_size(egui::vec2(width, 26.0), Sense::drag());
                sparkle(
                    ui.painter(),
                    rect.left_center() + egui::vec2(10.0, 0.0),
                    7.0,
                    ACCENT,
                );
                ui.painter().text(
                    rect.left_center() + egui::vec2(29.0, 0.0),
                    egui::Align2::LEFT_CENTER,
                    "Master Duel 对局助手",
                    FontId::proportional(13.0),
                    TEXT,
                );
                if drag.drag_started() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if settings_button(ui, settings.open).clicked() {
                        settings.open = !settings.open;
                    }
                });
            });
            ui.add_space(7.0);
            status::strip(ui, view);
            if view.stage == Stage::Error || view.read_error.is_some() {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(view.read_error.as_deref().unwrap_or(&view.status))
                            .size(11.0)
                            .color(Color32::LIGHT_RED),
                    );
                    if view.read_error.is_none() && ui.small_button("重试").clicked() {
                        action = Action::Retry;
                    }
                });
            }
        });

    egui::TopBottomPanel::bottom("composer")
        .frame(
            egui::Frame::new()
                .fill(BASE)
                .inner_margin(egui::Margin::symmetric(14, 14)),
        )
        .show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if ui
                    .add_enabled_ui(ready, |ui| shortcut_button(ui, "展开指导", 102.0, 0))
                    .inner
                    .clicked()
                {
                    action = Action::Guide;
                }
                if ui
                    .add_enabled_ui(ready, |ui| shortcut_button(ui, "快速回答", 102.0, 1))
                    .inner
                    .clicked()
                {
                    action = Action::QuickAnswer;
                }
                let can_continue = ready
                    && view
                        .messages
                        .iter()
                        .any(|message| message.role == "assistant");
                if ui
                    .add_enabled_ui(can_continue, |ui| shortcut_button(ui, "继续", 70.0, 2))
                    .inner
                    .clicked()
                {
                    action = Action::Continue;
                }
            });
            ui.add_space(9.0);
            let editor = egui::Frame::new()
                .fill(SURFACE)
                .stroke(Stroke::new(1.0_f32, LINE))
                .corner_radius(14)
                .inner_margin(egui::Margin::symmetric(12, 10));
            editor.show(ui, |ui| {
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 42.0).max(50.0);
                    let editor_id = egui::Id::new("chat-draft");
                    let enter = input::take_send_key(
                        ctx,
                        editor_id,
                        ready && !settings.open && !rich.has_clicked_card(ctx),
                    );
                    ui.allocate_ui(egui::vec2(width, 38.0), |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("draft-scroll")
                            .max_height(84.0)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::TextEdit::multiline(input)
                                        .id(editor_id)
                                        .return_key(egui::KeyboardShortcut::new(
                                            egui::Modifiers::SHIFT,
                                            egui::Key::Enter,
                                        ))
                                        .frame(false)
                                        .desired_rows(2)
                                        .desired_width(width)
                                        .font(FontId::proportional(12.5))
                                        .char_limit(8000),
                                );
                            });
                    });
                    let can_send = ready && !input.trim().is_empty();
                    let clicked = if busy {
                        if stop_button(ui).clicked() {
                            action = Action::Cancel;
                        }
                        false
                    } else {
                        ui.add_enabled_ui(can_send, send_button).inner.clicked()
                    };
                    if can_send && (clicked || enter) {
                        action = Action::Send;
                    }
                });
            });
        });

    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(BASE)
                .inner_margin(egui::Margin::symmetric(18, 8)),
        )
        .show(ctx, |ui| {
            // Only explicit user interactions and their answers belong in this view.
            let messages: Vec<_> = view
                .messages
                .iter()
                .filter(|m| matches!(m.role.as_str(), "user" | "assistant"))
                .collect();
            let response_in_progress = view.stage != Stage::Learning
                && view.stage != Stage::Waiting
                && (busy || view.generation.is_some());
            if messages.is_empty() && !response_in_progress {
                let center = ui.available_rect_before_wrap().center();
                sparkle(ui.painter(), center - egui::vec2(0.0, 15.0), 17.0, LINE);
                sparkle(ui.painter(), center + egui::vec2(22.0, 4.0), 5.0, LINE);
                return;
            }
            egui::ScrollArea::vertical()
                .id_salt("chat-scroll")
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    for message in messages {
                        ui.add_space(10.0);
                        if message.role == "user" {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                                egui::Frame::new()
                                    .fill(Color32::from_rgb(36, 42, 59))
                                    .corner_radius(CornerRadius {
                                        nw: 12,
                                        ne: 4,
                                        sw: 12,
                                        se: 12,
                                    })
                                    .inner_margin(egui::Margin::symmetric(12, 9))
                                    .show(ui, |ui| {
                                        ui.set_max_width((ui.available_width() - 28.0).max(80.0));
                                        rich.draw(ui, &message.text, false);
                                    });
                            });
                        } else {
                            ui.horizontal(|ui| {
                                let (rect, _) =
                                    ui.allocate_exact_size(egui::vec2(13.0, 14.0), Sense::hover());
                                sparkle(ui.painter(), rect.center(), 4.5, ACCENT);
                                ui.label(
                                    RichText::new("CODEX")
                                        .font(FontId::monospace(10.0))
                                        .color(MUTED),
                                );
                            });
                            ui.add_space(5.0);
                            if message.text.is_empty() && busy {
                                let (rect, _) =
                                    ui.allocate_exact_size(egui::vec2(34.0, 18.0), Sense::hover());
                                for index in 0..3 {
                                    ui.painter().circle_filled(
                                        rect.left_center()
                                            + egui::vec2(5.0 + index as f32 * 8.0, 0.0),
                                        1.8,
                                        MUTED,
                                    );
                                }
                            } else {
                                rich.draw(ui, &message.text, false);
                            }
                        }
                        ui.add_space(12.0);
                    }
                    if response_in_progress {
                        pending_answer(ui, view.generation.as_ref(), rich);
                    }
                });
        });
    if let Some(preferences) =
        settings_panel(ctx, settings, view.settings_revision, settings_was_open)
    {
        action = Action::Configure(preferences);
    }
    rich.show_clicked_card(ctx);
    action
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn elapsed(generation: Option<&Generation>) -> String {
    let seconds = generation
        .map(|generation| {
            generation
                .ended_at_unix_ms
                .unwrap_or_else(now_ms)
                .saturating_sub(generation.started_at_unix_ms)
                / 1000
        })
        .unwrap_or(0);
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

fn phase_label(generation: Option<&Generation>) -> &str {
    generation
        .map(|generation| generation.phase.label())
        .unwrap_or("准备中")
}

fn pending_answer(ui: &mut egui::Ui, generation: Option<&Generation>, rich: &rich_text::Renderer) {
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(13.0, 14.0), Sense::hover());
        sparkle(ui.painter(), rect.center(), 4.5, ACCENT);
        ui.label(
            RichText::new("CODEX")
                .font(FontId::monospace(10.0))
                .color(MUTED),
        );
    });
    ui.add_space(7.0);
    if let Some(generation) = generation.filter(|generation| !generation.answer_prefix.is_empty()) {
        rich.draw(
            ui,
            &generation.answer_prefix,
            generation.ended_at_unix_ms.is_none(),
        );
        ui.add_space(8.0);
    }
    ui.horizontal(|ui| {
        status::generation_icon(ui, generation);
        let failed =
            generation.is_some_and(|generation| generation.phase == GenerationPhase::Failed);
        ui.label(
            RichText::new(phase_label(generation))
                .size(11.0)
                .color(if failed {
                    Color32::from_rgb(220, 145, 147)
                } else {
                    MUTED
                }),
        );
        ui.label(
            RichText::new(elapsed(generation))
                .font(FontId::monospace(10.5))
                .color(MUTED),
        );
    });
    ui.add_space(12.0);
}

fn stop_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(32.0, 32.0), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "停止生成"));
    ui.painter().circle_filled(
        rect.center(),
        16.0,
        if response.hovered() {
            Color32::from_rgb(56, 63, 85)
        } else {
            Color32::from_rgb(39, 45, 61)
        },
    );
    ui.painter().rect_filled(
        egui::Rect::from_center_size(rect.center(), egui::vec2(10.0, 10.0)),
        2,
        ACCENT,
    );
    response
        .on_hover_text("停止生成")
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn sparkle(painter: &egui::Painter, center: egui::Pos2, radius: f32, color: Color32) {
    let inner = radius * 0.28;
    let points = [
        egui::vec2(0.0, -radius),
        egui::vec2(inner, -inner),
        egui::vec2(radius, 0.0),
        egui::vec2(inner, inner),
        egui::vec2(0.0, radius),
        egui::vec2(-inner, inner),
        egui::vec2(-radius, 0.0),
        egui::vec2(-inner, -inner),
    ];
    for index in 0..points.len() {
        painter.add(egui::Shape::convex_polygon(
            vec![
                center,
                center + points[index],
                center + points[(index + 1) % points.len()],
            ],
            color,
            Stroke::NONE,
        ));
    }
}

fn shortcut_button(ui: &mut egui::Ui, label: &str, width: f32, icon: u8) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 30.0), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    let fill = if response.hovered() && ui.is_enabled() {
        Color32::from_rgb(41, 48, 70)
    } else {
        Color32::from_rgb(29, 34, 48)
    };
    let ink = if ui.is_enabled() { ACCENT } else { MUTED };
    ui.painter().rect_filled(rect, 15, fill);
    ui.painter().rect_stroke(
        rect,
        15,
        Stroke::new(1.0_f32, LINE),
        egui::StrokeKind::Inside,
    );
    let center = rect.left_center() + egui::vec2(16.0, 0.0);
    match icon {
        1 => {
            // Compact lightning stroke.
            let points = [(2.0, -5.0), (-3.0, 0.5), (3.0, -0.5), (-2.0, 5.0)];
            ui.painter().add(egui::Shape::line(
                points
                    .into_iter()
                    .map(|(x, y)| center + egui::vec2(x, y))
                    .collect(),
                Stroke::new(1.2_f32, ink),
            ));
        }
        2 => {
            ui.painter().line_segment(
                [
                    center + egui::vec2(-4.0, 0.0),
                    center + egui::vec2(4.0, 0.0),
                ],
                Stroke::new(1.3_f32, ink),
            );
            ui.painter().add(egui::Shape::line(
                vec![
                    center + egui::vec2(0.0, -4.0),
                    center + egui::vec2(4.0, 0.0),
                    center + egui::vec2(0.0, 4.0),
                ],
                Stroke::new(1.3_f32, ink),
            ));
        }
        _ => sparkle(ui.painter(), center, 5.0, ink),
    }
    ui.painter().text(
        rect.left_center() + egui::vec2(31.0, 0.0),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::proportional(11.5),
        ink,
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn send_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(32.0, 32.0), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), "发送")
    });
    let enabled = ui.is_enabled();
    let fill = if enabled {
        if response.hovered() {
            Color32::from_rgb(177, 194, 255)
        } else {
            ACCENT
        }
    } else {
        Color32::from_rgb(47, 52, 65)
    };
    let ink = if enabled { BASE } else { MUTED };
    let center = rect.center();
    ui.painter().circle_filled(center, 16.0, fill);
    let stroke = Stroke::new(1.7_f32, ink);
    ui.painter().line_segment(
        [center + egui::vec2(0.0, 6.0), center - egui::vec2(0.0, 6.0)],
        stroke,
    );
    ui.painter().line_segment(
        [
            center + egui::vec2(-5.0, -1.0),
            center - egui::vec2(0.0, 6.0),
        ],
        stroke,
    );
    ui.painter().line_segment(
        [
            center + egui::vec2(5.0, -1.0),
            center - egui::vec2(0.0, 6.0),
        ],
        stroke,
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn settings_button(ui: &mut egui::Ui, selected: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(26.0, 26.0), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "模型设置"));
    if selected || response.hovered() {
        ui.painter().rect_filled(rect, 7, SURFACE);
    }
    let ink = if selected { ACCENT } else { MUTED };
    for (row, knob) in [(7.0, 10.0), (13.0, 17.0), (19.0, 12.0)] {
        let origin = rect.left_top();
        ui.painter().line_segment(
            [
                origin + egui::vec2(5.0, row),
                origin + egui::vec2(21.0, row),
            ],
            Stroke::new(1.1_f32, ink),
        );
        ui.painter()
            .circle_filled(origin + egui::vec2(knob, row), 2.3, BASE);
        ui.painter().circle_stroke(
            origin + egui::vec2(knob, row),
            2.0,
            Stroke::new(1.1_f32, ink),
        );
    }
    response
        .on_hover_text("模型设置")
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn effort_label(value: &str) -> &str {
    match value {
        "none" => "无",
        "minimal" => "极低",
        "low" => "低",
        "medium" => "中",
        "high" => "高",
        "xhigh" => "极高",
        "max" => "最大",
        "ultra" => "极致",
        _ => value,
    }
}

fn settings_panel(
    ctx: &egui::Context,
    settings: &mut SettingsUi,
    revision: u64,
    was_open: bool,
) -> Option<AgentPreferences> {
    if !settings.open {
        return None;
    }
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        settings.open = false;
        ctx.memory_mut(|memory| memory.close_popup());
        return None;
    }
    let before = settings.draft.clone();
    let content_width = (ctx.screen_rect().width() - 48.0).clamp(180.0, 256.0);
    let position = egui::pos2(ctx.screen_rect().right() - content_width - 44.0, 55.0);
    let mut model_popup_layer = None;
    let panel = egui::Window::new("agent-settings")
        .id(egui::Id::new("agent-settings-panel"))
        .title_bar(false)
        .resizable(false)
        .collapsible(false)
        .movable(false)
        .fixed_pos(position)
        .default_width(content_width)
        .frame(
            egui::Frame::new()
                .fill(Color32::from_rgb(26, 29, 39))
                .stroke(Stroke::new(1.0_f32, LINE))
                .corner_radius(14)
                .inner_margin(16)
                .shadow(egui::epaint::Shadow {
                    offset: [0, 6],
                    blur: 22,
                    spread: 0,
                    color: Color32::from_black_alpha(90),
                }),
        )
        .show(ctx, |ui| {
            ui.set_width(content_width);
            ui.horizontal(|ui| {
                ui.label(RichText::new("模型设置").size(12.5).color(TEXT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("×").size(16.0).color(MUTED))
                                .frame(false),
                        )
                        .clicked()
                    {
                        settings.open = false;
                    }
                });
            });
            ui.add_space(10.0);
            ui.add_enabled_ui(
                settings.pending_revision.is_none() && !settings.models.is_empty(),
                |ui| {
                    ui.label(RichText::new("模型").size(10.5).color(MUTED));
                    let selected_name = settings
                        .models
                        .iter()
                        .find(|model| Some(&model.id) == settings.draft.model.as_ref())
                        .map(|model| model.label.clone())
                        .unwrap_or_else(|| {
                            settings
                                .draft
                                .model
                                .clone()
                                .unwrap_or_else(|| "默认".into())
                        });
                    ui.scope(|ui| {
                        ui.spacing_mut().button_padding = egui::vec2(10.0, 8.0);
                        ui.visuals_mut().widgets.inactive.corner_radius = CornerRadius::same(7);
                        ui.visuals_mut().widgets.hovered.corner_radius = CornerRadius::same(7);
                        ui.visuals_mut().widgets.active.corner_radius = CornerRadius::same(7);
                        ui.visuals_mut().widgets.inactive.weak_bg_fill =
                            Color32::from_rgb(34, 38, 50);
                        ui.visuals_mut().widgets.hovered.weak_bg_fill =
                            Color32::from_rgb(43, 51, 74);
                        ui.visuals_mut().widgets.active.weak_bg_fill =
                            Color32::from_rgb(43, 51, 74);
                        egui::ComboBox::from_id_salt("agent-model")
                            .selected_text(RichText::new(selected_name).size(12.0))
                            .width(ui.available_width())
                            .height(190.0)
                            .show_ui(ui, |ui| {
                                model_popup_layer = Some(ui.layer_id());
                                for model in &settings.models {
                                    ui.selectable_value(
                                        &mut settings.draft.model,
                                        Some(model.id.clone()),
                                        &model.label,
                                    );
                                }
                            });
                    });
                    if before.model != settings.draft.model {
                        if let Ok(normalized) = settings.draft.normalize(&settings.models) {
                            settings.draft = normalized;
                        }
                    }
                    ui.add_space(12.0);
                    ui.label(RichText::new("推理强度").size(10.5).color(MUTED));
                    let model = settings
                        .models
                        .iter()
                        .find(|model| Some(&model.id) == settings.draft.model.as_ref())
                        .cloned();
                    if let Some(model) = &model {
                        let width = (ui.available_width() - 12.0) / 3.0;
                        egui::Grid::new("reasoning-options")
                            .num_columns(3)
                            .spacing(egui::vec2(6.0, 6.0))
                            .show(ui, |ui| {
                                for (index, effort) in model.reasoning_efforts.iter().enumerate() {
                                    let chosen = settings
                                        .draft
                                        .reasoning_effort
                                        .as_ref()
                                        .or(model.default_reasoning_effort.as_ref())
                                        == Some(effort);
                                    let button = egui::Button::new(
                                        RichText::new(effort_label(effort))
                                            .size(11.5)
                                            .color(if chosen { ACCENT } else { MUTED }),
                                    )
                                    .fill(if chosen {
                                        Color32::from_rgb(43, 51, 77)
                                    } else {
                                        BASE
                                    })
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        if chosen {
                                            ACCENT.gamma_multiply(0.45)
                                        } else {
                                            LINE
                                        },
                                    ))
                                    .corner_radius(7);
                                    if ui.add_sized([width, 29.0], button).clicked() {
                                        settings.draft.reasoning_effort = Some(effort.clone());
                                    }
                                    if index % 3 == 2 {
                                        ui.end_row();
                                    }
                                }
                            });
                    }
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("快速模式").size(12.0))
                            .on_hover_text("更快响应，消耗更多额度");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_enabled_ui(
                                model.as_ref().is_some_and(|model| model.supports_fast),
                                |ui| {
                                    if fast_toggle(ui, settings.draft.fast_mode).clicked() {
                                        settings.draft.fast_mode = !settings.draft.fast_mode;
                                    }
                                },
                            );
                        });
                    });
                },
            );
            if let Some(error) = &settings.error {
                ui.add_space(8.0);
                ui.label(RichText::new(error).size(10.5).color(Color32::LIGHT_RED));
            }
        });
    if was_open
        && panel
            .as_ref()
            .is_some_and(|panel| panel.response.clicked_elsewhere())
    {
        let pointer_layer = ctx
            .pointer_latest_pos()
            .and_then(|pos| ctx.layer_id_at(pos));
        // The model ComboBox is a child popup outside the settings rectangle.
        if model_popup_layer.is_none() || pointer_layer != model_popup_layer {
            settings.open = false;
            ctx.memory_mut(|memory| memory.close_popup());
        }
    }
    if settings.draft != before {
        settings.pending_revision = Some(revision);
        settings.error = None;
        Some(settings.draft.clone())
    } else {
        None
    }
}

fn fast_toggle(ui: &mut egui::Ui, enabled: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(34.0, 20.0), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Checkbox, ui.is_enabled(), "快速模式")
    });
    let fill = if enabled {
        ACCENT
    } else {
        Color32::from_rgb(54, 60, 76)
    };
    ui.painter().rect_filled(rect, 10, fill);
    let center = egui::pos2(
        if enabled {
            rect.right() - 10.0
        } else {
            rect.left() + 10.0
        },
        rect.center().y,
    );
    ui.painter().circle_filled(
        center,
        6.5,
        if enabled {
            BASE
        } else {
            Color32::from_rgb(182, 192, 210)
        },
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

#[cfg(test)]
mod interaction_tests {
    use super::*;

    fn pointer(pos: egui::Pos2, pressed: bool) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            },
        ]
    }

    fn frame(
        ctx: &egui::Context,
        settings: &mut SettingsUi,
        events: Vec<egui::Event>,
        was_open: bool,
    ) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(420.0, 620.0),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |_| {});
                settings_panel(ctx, settings, 0, was_open);
            },
        )
    }

    #[test]
    fn settings_outside_click_dismisses_but_the_opening_click_does_not() {
        let ctx = egui::Context::default();
        let mut settings = SettingsUi::new(Default::default(), vec![], None);
        settings.open = true;
        for _ in 0..3 {
            frame(&ctx, &mut settings, vec![], false);
        }
        for pressed in [true, false] {
            frame(
                &ctx,
                &mut settings,
                pointer(egui::pos2(10.0, 10.0), pressed),
                false,
            );
        }
        assert!(settings.open);
        for pressed in [true, false] {
            frame(
                &ctx,
                &mut settings,
                pointer(egui::pos2(15.0, 500.0), pressed),
                true,
            );
        }
        assert!(!settings.open);
    }

    #[test]
    fn choosing_a_model_in_the_child_popup_keeps_settings_open() {
        let ctx = egui::Context::default();
        let models = (0..12)
            .map(|i| ModelOption {
                id: format!("model-{i}"),
                label: format!("Model {i}"),
                reasoning_efforts: vec![],
                default_reasoning_effort: None,
                supports_fast: false,
            })
            .collect();
        let mut settings = SettingsUi::new(
            AgentPreferences {
                model: Some("model-0".into()),
                ..Default::default()
            },
            models,
            None,
        );
        settings.open = true;
        let mut output = frame(&ctx, &mut settings, vec![], false);
        for _ in 0..3 {
            output = frame(&ctx, &mut settings, vec![], true);
        }
        let text_center = |output: &egui::FullOutput, wanted: &str| {
            output
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) if text.galley.job.text == wanted => {
                        Some(text.pos + text.galley.rect.center().to_vec2())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing visible label {wanted}"))
        };
        let button = text_center(&output, "Model 0");
        for pressed in [true, false] {
            frame(&ctx, &mut settings, pointer(button, pressed), true);
        }
        output = frame(&ctx, &mut settings, vec![], true);
        let choice = text_center(&output, "Model 8");
        for pressed in [true, false] {
            frame(&ctx, &mut settings, pointer(choice, pressed), true);
        }
        assert_eq!(settings.draft.model.as_deref(), Some("model-8"));
        assert!(settings.open);
    }
}
