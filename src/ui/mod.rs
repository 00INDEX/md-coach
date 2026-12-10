use eframe::egui::{self, Color32, CornerRadius, FontId, RichText, Sense, Stroke};
pub(crate) mod diagnostics;
mod input;
mod plan_view;
mod references;
pub(crate) mod rich_text;
mod status;

use crate::coach::{
    controller::{
        Generation, GenerationPhase, Latency, SettingChange, Stage, View, AUTO_HINT_LABEL,
    },
    plan,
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
    /// The player marked this 0-based step of the tracked plan as current.
    SetStep(usize),
    /// A setting changed in the settings panel.
    Setting(SettingChange),
}

pub struct SettingsUi {
    pub open: bool,
    pub draft: AgentPreferences,
    pub models: Vec<ModelOption>,
    /// Models the small model can be chosen from (its own service's list).
    pub fast_models: Vec<ModelOption>,
    error: Option<String>,
    pending_revision: Option<u64>,
    observed_revision: u64,
}

impl SettingsUi {
    pub fn new(draft: AgentPreferences, models: Vec<ModelOption>, error: Option<String>) -> Self {
        Self {
            open: false,
            draft,
            fast_models: models.clone(),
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
    let mut style = (*ctx.global_style()).clone();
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
    ctx.set_global_style(style);
}

pub fn draw(
    root: &mut egui::Ui,
    view: &View,
    input: &mut String,
    busy: bool,
    ready: bool,
    settings: &mut SettingsUi,
    rich: &rich_text::Renderer,
) -> Action {
    let ctx = &root.ctx().clone();
    let mut action = Action::None;
    let settings_was_open = settings.open;
    settings.synchronize(view);
    egui::Panel::top("header")
        .frame(
            egui::Frame::new()
                .fill(BASE)
                .inner_margin(egui::Margin::symmetric(14, 9)),
        )
        .show(root, |ui| {
            // One row: the status chips double as the drag handle, so the
            // overlay spends its height on advice instead of a title.
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 34.0).max(94.0);
                let (rect, drag) = ui.allocate_exact_size(egui::vec2(width, 26.0), Sense::drag());
                let mut strip = ui.new_child(egui::UiBuilder::new().max_rect(rect));
                status::strip(&mut strip, view);
                if drag.drag_started() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if settings_button(ui, settings.open).clicked() {
                        settings.open = !settings.open;
                    }
                });
            });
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

    egui::Panel::bottom("composer")
        .frame(
            egui::Frame::new()
                .fill(BASE)
                .inner_margin(egui::Margin::symmetric(12, 9)),
        )
        .show(root, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if ui
                    .add_enabled_ui(ready, |ui| shortcut_button(ui, "展开指导", 96.0, 0))
                    .inner
                    .clicked()
                {
                    action = Action::Guide;
                }
                if ui
                    .add_enabled_ui(ready, |ui| shortcut_button(ui, "快速回答", 96.0, 1))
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
                    .add_enabled_ui(can_continue, |ui| shortcut_button(ui, "继续", 66.0, 2))
                    .inner
                    .clicked()
                {
                    action = Action::Continue;
                }
            });
            ui.add_space(5.0);
            let editor = egui::Frame::new()
                .fill(SURFACE)
                .stroke(Stroke::new(1.0_f32, LINE))
                .corner_radius(12)
                .inner_margin(egui::Margin::symmetric(12, 5));
            editor.show(ui, |ui| {
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 36.0).max(50.0);
                    let editor_id = egui::Id::unique("chat-draft");
                    let enter = input::take_send_key(
                        ctx,
                        editor_id,
                        ready && !settings.open && !rich.has_clicked_card(ctx),
                    );
                    ui.allocate_ui(egui::vec2(width, 26.0), |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("draft-scroll")
                            .max_height(84.0)
                            // One line at rest; the default minimum would
                            // reserve room for several rows of an empty draft.
                            .min_scrolled_height(22.0)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::TextEdit::multiline(input)
                                        .id(editor_id)
                                        .return_key(egui::KeyboardShortcut::new(
                                            egui::Modifiers::SHIFT,
                                            egui::Key::Enter,
                                        ))
                                        .frame(egui::Frame::NONE)
                                        .desired_rows(1)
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
        .show(root, |ui| {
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
            let tracked = view.plan.and_then(|progress| {
                let message = view.messages.get(progress.message_index)?;
                let parsed = plan::parse(&message.text, false)?;
                Some((progress, parsed))
            });
            if let Some((progress, parsed)) = &tracked {
                if let Some(step) = plan_view::now_banner(ui, rich, parsed, progress.current) {
                    action = Action::SetStep(step);
                }
                ui.add_space(4.0);
            }
            egui::ScrollArea::vertical()
                .id_salt("chat-scroll")
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    let last_answer = messages.iter().rposition(|m| m.role == "assistant");
                    for (index, message) in messages.into_iter().enumerate() {
                        ui.add_space(6.0);
                        if message.role == "user" && is_shortcut(&message.text) {
                            // A button press carries no content of its own.
                            divider(ui, &message.text);
                        } else if message.role == "user" {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                                egui::Frame::new()
                                    .fill(Color32::from_rgb(36, 42, 59))
                                    .corner_radius(CornerRadius {
                                        nw: 12,
                                        ne: 4,
                                        sw: 12,
                                        se: 12,
                                    })
                                    .inner_margin(egui::Margin::symmetric(12, 7))
                                    .show(ui, |ui| {
                                        ui.set_max_width((ui.available_width() - 28.0).max(80.0));
                                        rich.draw(ui, &message.text, false);
                                    });
                            });
                        } else {
                            let progress = tracked
                                .as_ref()
                                .filter(|(progress, _)| progress.message_index == index)
                                .map(|(progress, _)| progress.current);
                            // Only the newest answer and the route being
                            // followed stay open; older ones fold to one line.
                            let foldable = last_answer != Some(index) && progress.is_none();
                            if foldable && !folded_answer(ui, index, &message.text) {
                                ui.add_space(2.0);
                                continue;
                            }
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
                            } else if let Some(parsed) = plan::parse(&message.text, false) {
                                if let Some(step) =
                                    plan_view::board(ui, rich, &parsed, progress, false)
                                {
                                    action = Action::SetStep(step);
                                }
                            } else {
                                rich.draw(ui, &message.text, false);
                            }
                            if let Some(latency) =
                                view.last_latency.filter(|_| last_answer == Some(index))
                            {
                                ui.add_space(2.0);
                                ui.label(
                                    RichText::new(latency_label(latency))
                                        .font(FontId::proportional(10.0))
                                        .color(MUTED.gamma_multiply(0.8)),
                                );
                            }
                        }
                        ui.add_space(6.0);
                    }
                    if response_in_progress {
                        pending_answer(ui, view.generation.as_ref(), rich);
                    }
                });
        });
    let mut values = PanelValues {
        auto_quick: view.auto_quick_answer,
        fast_model: view.fast_model.clone(),
        guide_steps: view.guide_max_steps,
    };
    if let Some(preferences) = settings_panel(
        ctx,
        settings,
        view.settings_revision,
        settings_was_open,
        &mut values,
    ) {
        action = Action::Configure(preferences);
    }
    // Later checks win, as before the panel was split into components.
    if values.fast_model != view.fast_model {
        action = Action::Setting(SettingChange::FastModel(values.fast_model.clone()));
    }
    if values.guide_steps != view.guide_max_steps {
        action = Action::Setting(SettingChange::GuideSteps(values.guide_steps));
    }
    if values.auto_quick != view.auto_quick_answer {
        action = Action::Setting(SettingChange::AutoQuick(values.auto_quick));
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

fn is_shortcut(text: &str) -> bool {
    matches!(text, "展开指导" | "快速回答" | "继续") || text == AUTO_HINT_LABEL
}

/// A thin rule with a small centred caption.
fn divider(ui: &mut egui::Ui, label: &str) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 16.0), Sense::hover());
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(10.5), MUTED);
    let half = galley.size().x * 0.5 + 9.0;
    let center = rect.center();
    let stroke = Stroke::new(1.0_f32, LINE);
    ui.painter()
        .line_segment([rect.left_center(), center - egui::vec2(half, 0.0)], stroke);
    ui.painter().line_segment(
        [center + egui::vec2(half, 0.0), rect.right_center()],
        stroke,
    );
    ui.painter()
        .galley(center - galley.size() * 0.5, galley, MUTED);
}

/// First line of an answer without markup, for its folded row.
fn answer_summary(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut summary = String::new();
    let mut rest = line.trim_start_matches(['#', '>', ' ']);
    while let Some(start) = rest.find("[[") {
        summary.push_str(&rest[..start]);
        let Some(end) = rest[start..].find("]]") else {
            rest = &rest[start + 2..];
            continue;
        };
        let token = &rest[start + 2..start + end];
        if let Some(name) = token.strip_prefix("card:") {
            summary.push_str(name);
        }
        rest = &rest[start + end + 2..];
    }
    summary.push_str(rest);
    summary.replace("**", "")
}

/// Draws the one-line row of an older answer. Returns whether it is unfolded.
fn folded_answer(ui: &mut egui::Ui, index: usize, text: &str) -> bool {
    let id = egui::Id::unique(("answer-unfolded", index));
    let mut open = ui.data(|data| data.get_temp::<bool>(id)).unwrap_or(false);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 22.0), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::DisclosureTriangle, true, "较早的回答")
    });
    if response.hovered() {
        ui.painter().rect_filled(rect, 6, SURFACE);
    }
    let c = rect.left_center() + egui::vec2(9.0, 0.0);
    let chevron = if open {
        vec![
            c + egui::vec2(-3.5, -1.5),
            c + egui::vec2(0.0, 2.0),
            c + egui::vec2(3.5, -1.5),
        ]
    } else {
        vec![
            c + egui::vec2(-1.5, -3.5),
            c + egui::vec2(2.0, 0.0),
            c + egui::vec2(-1.5, 3.5),
        ]
    };
    ui.painter()
        .add(egui::Shape::line(chevron, Stroke::new(1.2_f32, MUTED)));
    let mut job = egui::text::LayoutJob::simple_singleline(
        answer_summary(text),
        FontId::proportional(11.5),
        MUTED,
    );
    job.wrap.max_width = (rect.width() - 26.0).max(20.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
    ui.painter().galley(
        rect.left_center() + egui::vec2(20.0, -galley.size().y * 0.5),
        galley,
        MUTED,
    );
    if response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
    {
        open = !open;
        ui.data_mut(|data| data.insert_temp(id, open));
    }
    open
}

fn latency_label(latency: Latency) -> String {
    let seconds = |ms: u64| format!("{:.1}", ms as f64 / 1000.0);
    let source = if latency.fast { "小模型 · " } else { "" };
    source.to_owned()
        + &match latency.first_text_ms {
            Some(first) => format!(
                "用时 {} 秒 · 首字 {} 秒",
                seconds(latency.total_ms),
                seconds(first)
            ),
            None => format!("用时 {} 秒", seconds(latency.total_ms)),
        }
}

fn phase_label(generation: Option<&Generation>) -> &str {
    generation
        .map(|generation| generation.phase.label())
        .unwrap_or("准备中")
}

fn pending_answer(ui: &mut egui::Ui, generation: Option<&Generation>, rich: &rich_text::Renderer) {
    ui.add_space(6.0);
    if let Some(generation) = generation.filter(|generation| !generation.answer_prefix.is_empty()) {
        let streaming = generation.ended_at_unix_ms.is_none();
        // Steps appear as cards while they stream, so the first action can be
        // read and performed before the rest of the route has arrived.
        if let Some(parsed) = plan::parse(&generation.answer_prefix, streaming) {
            plan_view::board(ui, rich, &parsed, None, streaming);
        } else {
            rich.draw(ui, &generation.answer_prefix, streaming);
        }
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
    let (rect, response) = ui.allocate_exact_size(egui::vec2(26.0, 26.0), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "停止生成"));
    ui.painter().circle_filled(
        rect.center(),
        13.0,
        if response.hovered() {
            Color32::from_rgb(56, 63, 85)
        } else {
            Color32::from_rgb(39, 45, 61)
        },
    );
    ui.painter().rect_filled(
        egui::Rect::from_center_size(rect.center(), egui::vec2(8.0, 8.0)),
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
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 26.0), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
    let fill = if response.hovered() && ui.is_enabled() {
        Color32::from_rgb(41, 48, 70)
    } else {
        Color32::from_rgb(29, 34, 48)
    };
    let ink = if ui.is_enabled() { ACCENT } else { MUTED };
    ui.painter().rect_filled(rect, 13, fill);
    ui.painter().rect_stroke(
        rect,
        13,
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
    let (rect, response) = ui.allocate_exact_size(egui::vec2(26.0, 26.0), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), "发送"));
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
    ui.painter().circle_filled(center, 13.0, fill);
    let stroke = Stroke::new(1.6_f32, ink);
    ui.painter().line_segment(
        [center + egui::vec2(0.0, 5.0), center - egui::vec2(0.0, 5.0)],
        stroke,
    );
    ui.painter().line_segment(
        [
            center + egui::vec2(-4.0, -1.0),
            center - egui::vec2(0.0, 5.0),
        ],
        stroke,
    );
    ui.painter().line_segment(
        [
            center + egui::vec2(4.0, -1.0),
            center - egui::vec2(0.0, 5.0),
        ],
        stroke,
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn settings_button(ui: &mut egui::Ui, selected: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(26.0, 26.0), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "模型设置"));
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

/// What a typed step count means: `Some(None)` for an empty field (write the
/// whole route), `Some(Some(n))` for an accepted number, `None` to ignore.
fn parse_guide_steps(text: &str) -> Option<Option<u32>> {
    let text = text.trim();
    if text.is_empty() {
        return Some(None);
    }
    text.parse::<u32>()
        .ok()
        .filter(|steps| (1..=crate::coach::preferences::GUIDE_MAX_STEPS_LIMIT).contains(steps))
        .map(Some)
}

/// A number field for the step cap next to a “展开到底” choice. Laid out
/// right to left.
fn guide_steps_input(ui: &mut egui::Ui, steps: &mut Option<u32>) {
    if ui
        .selectable_label(steps.is_none(), RichText::new("展开到底").size(12.0))
        .clicked()
    {
        *steps = None;
    }
    ui.label(RichText::new("步").size(12.0).color(MUTED));
    let id = ui.scope_id().with("guide-steps-text");
    let shown = steps.map(|steps| steps.to_string()).unwrap_or_default();
    let mut text = ui
        .data(|data| data.get_temp::<String>(id))
        .unwrap_or_else(|| shown.clone());
    let response = ui.add(
        egui::TextEdit::singleline(&mut text)
            .desired_width(34.0)
            .char_limit(2)
            .hint_text("—")
            .align(egui::Align2::CENTER_CENTER),
    );
    if response.changed() {
        text.retain(|c| c.is_ascii_digit());
        if let Some(parsed) = parse_guide_steps(&text) {
            *steps = parsed;
        }
    } else if !response.has_focus() {
        // Follow the saved value, dropping anything typed that was not accepted.
        text = shown;
    }
    ui.data_mut(|data| data.insert_temp(id, text));
}

/// Settings that take effect at once, outside the main model draft.
struct PanelValues {
    auto_quick: bool,
    fast_model: Option<String>,
    guide_steps: Option<u32>,
}

fn settings_panel(
    ctx: &egui::Context,
    settings: &mut SettingsUi,
    revision: u64,
    was_open: bool,
    values: &mut PanelValues,
) -> Option<AgentPreferences> {
    if !settings.open {
        return None;
    }
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        settings.open = false;
        egui::Popup::close_all(ctx);
        return None;
    }
    let before = settings.draft.clone();
    let content_width = (ctx.content_rect().width() - 48.0).clamp(180.0, 256.0);
    let position = egui::pos2(ctx.content_rect().right() - content_width - 44.0, 55.0);
    // Model lists open as child popups outside the panel rectangle.
    let mut popup_layer = None;
    let panel = egui::Window::new("agent-settings")
        .id(egui::Id::unique("agent-settings-panel"))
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
            panel_header(ui, &mut settings.open);
            ui.add_space(10.0);
            main_model_section(ui, settings, &before, &mut popup_layer);
            ui.add_space(8.0);
            fast_model_picker(
                ui,
                &mut values.fast_model,
                &settings.fast_models,
                &mut popup_layer,
            );
            ui.add_space(8.0);
            setting_row(
                ui,
                "每次展开步数",
                "“展开指导”和“继续”一次最多给出几步（1～20）；步数少则回答快，被打断时浪费也少",
                |ui| guide_steps_input(ui, &mut values.guide_steps),
            );
            ui.add_space(6.0);
            setting_row(
                ui,
                "自动提示",
                "出现响应窗口时自动给出一步建议；每次都会发起一次请求",
                |ui| {
                    if fast_toggle(ui, values.auto_quick, "自动提示").clicked() {
                        values.auto_quick = !values.auto_quick;
                    }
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
        if popup_layer.is_none() || pointer_layer != popup_layer {
            settings.open = false;
            egui::Popup::close_all(ctx);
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

fn panel_header(ui: &mut egui::Ui, open: &mut bool) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("模型设置").size(12.5).color(TEXT));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add(egui::Button::new(RichText::new("×").size(16.0).color(MUTED)).frame(false))
                .clicked()
            {
                *open = false;
            }
        });
    });
}

/// A labelled row with its control on the right.
fn setting_row(ui: &mut egui::Ui, label: &str, hint: &str, control: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(12.0))
            .on_hover_text(hint);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), control);
    });
}

fn section_label(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.label(RichText::new(text).size(10.5).color(MUTED))
}

/// Main model, reasoning effort and fast mode: edits to the draft that the
/// caller sends as one `Configure` action.
fn main_model_section(
    ui: &mut egui::Ui,
    settings: &mut SettingsUi,
    before: &AgentPreferences,
    popup_layer: &mut Option<egui::LayerId>,
) {
    ui.add_enabled_ui(
        settings.pending_revision.is_none() && !settings.models.is_empty(),
        |ui| {
            section_label(ui, "模型");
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
                let widgets = &mut ui.visuals_mut().widgets;
                for state in [
                    &mut widgets.inactive,
                    &mut widgets.hovered,
                    &mut widgets.active,
                ] {
                    state.corner_radius = CornerRadius::same(7);
                }
                widgets.inactive.weak_bg_fill = Color32::from_rgb(34, 38, 50);
                widgets.hovered.weak_bg_fill = Color32::from_rgb(43, 51, 74);
                widgets.active.weak_bg_fill = Color32::from_rgb(43, 51, 74);
                egui::ComboBox::from_id_salt("agent-model")
                    .selected_text(RichText::new(selected_name).size(12.0))
                    .width(ui.available_width())
                    .height(190.0)
                    .show_ui(ui, |ui| {
                        *popup_layer = Some(ui.layer_id());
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
            section_label(ui, "推理强度");
            let model = settings
                .models
                .iter()
                .find(|model| Some(&model.id) == settings.draft.model.as_ref())
                .cloned();
            if let Some(model) = &model {
                effort_grid(ui, model, &mut settings.draft);
            }
            ui.add_space(12.0);
            ui.separator();
            ui.add_space(6.0);
            setting_row(
                ui,
                "快速模式",
                "更快响应，消耗更多额度",
                |ui| {
                    ui.add_enabled_ui(
                        model.as_ref().is_some_and(|model| model.supports_fast),
                        |ui| {
                            if fast_toggle(ui, settings.draft.fast_mode, "快速模式").clicked() {
                                settings.draft.fast_mode = !settings.draft.fast_mode;
                            }
                        },
                    );
                },
            );
        },
    );
}

/// The model's reasoning levels as a three-column button grid.
fn effort_grid(ui: &mut egui::Ui, model: &ModelOption, draft: &mut AgentPreferences) {
    let width = (ui.available_width() - 12.0) / 3.0;
    egui::Grid::new("reasoning-options")
        .num_columns(3)
        .spacing(egui::vec2(6.0, 6.0))
        .show(ui, |ui| {
            for (index, effort) in model.reasoning_efforts.iter().enumerate() {
                let chosen = draft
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
                    draft.reasoning_effort = Some(effort.clone());
                }
                if index % 3 == 2 {
                    ui.end_row();
                }
            }
        });
}

fn fast_model_picker(
    ui: &mut egui::Ui,
    fast_model: &mut Option<String>,
    models: &[ModelOption],
    popup_layer: &mut Option<egui::LayerId>,
) {
    section_label(ui, "判断用小模型").on_hover_text("对局中匹配路线、快速回答和自动提示使用的模型");
    let selected = fast_model.clone().unwrap_or_else(|| "跟随主模型".into());
    egui::ComboBox::from_id_salt("agent-fast-model")
        .selected_text(RichText::new(selected).size(12.0))
        .width(ui.available_width())
        .height(190.0)
        .show_ui(ui, |ui| {
            *popup_layer = Some(ui.layer_id());
            ui.selectable_value(fast_model, None, "跟随主模型");
            for model in models {
                ui.selectable_value(fast_model, Some(model.id.clone()), &model.label);
            }
        });
}

fn fast_toggle(ui: &mut egui::Ui, enabled: bool, label: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(34.0, 20.0), Sense::click());
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::CheckBox, ui.is_enabled(), label));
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

    #[test]
    fn typed_guide_steps_accept_a_number_or_empty_for_the_whole_route() {
        assert_eq!(parse_guide_steps(""), Some(None));
        assert_eq!(parse_guide_steps(" 3 "), Some(Some(3)));
        assert_eq!(parse_guide_steps("20"), Some(Some(20)));
        for rejected in ["0", "21", "x"] {
            assert_eq!(parse_guide_steps(rejected), None);
        }
    }

    #[test]
    fn folded_rows_show_plain_first_lines_and_only_buttons_become_dividers() {
        assert_eq!(
            answer_summary(
                "\n**终场：[[card:灰流丽]]＋盖放[[card:无限泡影]]**\n1. 【召唤】[[card:灰流丽]]"
            ),
            "终场：灰流丽＋盖放无限泡影"
        );
        assert_eq!(
            answer_summary("【发动】[[card:灰流丽]]：检查[[zone:self.graveyard]]"),
            "【发动】灰流丽：检查"
        );
        assert_eq!(answer_summary("### 结论 [[card:未闭合"), "结论 card:未闭合");
        assert_eq!(answer_summary(""), "");
        for label in ["展开指导", "快速回答", "继续", AUTO_HINT_LABEL] {
            assert!(is_shortcut(label));
        }
        assert!(!is_shortcut("继续说说第 3 步"));
    }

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
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(420.0, 620.0),
                )),
                events,
                ..Default::default()
            },
            |root| {
                let ctx = &root.ctx().clone();
                egui::CentralPanel::default().show(root, |_| {});
                settings_panel(
                    ctx,
                    settings,
                    0,
                    was_open,
                    &mut PanelValues {
                        auto_quick: false,
                        fast_model: None,
                        guide_steps: None,
                    },
                );
            },
        );
        // Nothing is painted here, so the font atlas updates are not needed.
        output.textures_delta.clear();
        output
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
        let choice = text_center(&output, "Model 5");
        for pressed in [true, false] {
            frame(&ctx, &mut settings, pointer(choice, pressed), true);
        }
        assert_eq!(settings.draft.model.as_deref(), Some("model-5"));
        assert!(settings.open);
    }
}
