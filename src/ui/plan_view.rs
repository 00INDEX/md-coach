//! Step board: a plan answer drawn as glanceable step cards with progress.
//!
//! Purely presentational. Progress comes from the controller; a click only
//! reports which step the player chose as current.

use super::{rich_text::Renderer, ACCENT, LINE, MUTED, TEXT};
use crate::coach::plan::{DetailKind, Plan, Step};
use eframe::egui::{self, Color32, FontId, RichText, Sense, Stroke};

const DONE: Color32 = Color32::from_rgb(120, 201, 166);
const BRANCH: Color32 = Color32::from_rgb(229, 187, 122);

fn tag_color(tag: &str) -> Color32 {
    // Three families only: putting a card on the field, fighting, and
    // everything else an effect does. Passive choices stay neutral.
    let any = |words: &[&str]| words.iter().any(|word| tag.contains(word));
    if any(&["不响应", "结束", "等待", "保留", "跳过"]) {
        MUTED
    } else if any(&[
        "召唤", "特召", "连接", "同调", "超量", "融合", "仪式", "灵摆",
    ]) {
        Color32::from_rgb(226, 190, 132)
    } else if any(&["攻击", "战斗"]) {
        Color32::from_rgb(225, 144, 153)
    } else {
        ACCENT
    }
}

/// Fixed-width so every step body starts at the same column.
fn tag_chip(ui: &mut egui::Ui, tag: &str) {
    let color = tag_color(tag);
    let size = super::rich_text::text_size(ui) - 1.0;
    let galley = ui
        .fonts_mut(|fonts| fonts.layout_no_wrap(tag.to_owned(), FontId::proportional(size), color));
    let width = (galley.size().x + 12.0).max(40.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 24.0), Sense::hover());
    let pill = rect.shrink2(egui::vec2(0.0, 2.5));
    ui.painter()
        .rect_filled(pill, 5, color.gamma_multiply(0.13));
    ui.painter()
        .galley(pill.center() - galley.size() * 0.5, galley, color);
}

fn step_line(ui: &mut egui::Ui, rich: &Renderer, step: &Step, strong: bool, streaming: bool) {
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 7.0;
        tag_chip(ui, &step.tag);
        ui.vertical(|ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(3.0, 3.0);
                ui.spacing_mut().interact_size.y = 24.0;
                rich.inline_parts(ui, &step.body, strong, streaming);
            });
            details(ui, rich, step, streaming);
        });
    });
}

fn details(ui: &mut egui::Ui, rich: &Renderer, step: &Step, streaming: bool) {
    for detail in &step.details {
        ui.horizontal_wrapped(|ui| {
            // Secondary lines keep the body size even under an enlarged step.
            ui.style_mut().override_font_id = None;
            ui.spacing_mut().item_spacing = egui::vec2(3.0, 3.0);
            ui.spacing_mut().interact_size.y = 24.0;
            match detail.kind {
                DetailKind::Branch => {
                    // Drawn, not typed: the arrow glyph is missing from some
                    // system fonts and would show as an empty box.
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 24.0), Sense::hover());
                    let c = rect.center();
                    ui.painter().add(egui::Shape::line(
                        vec![
                            c + egui::vec2(-4.0, -6.0),
                            c + egui::vec2(-4.0, 1.0),
                            c + egui::vec2(4.0, 1.0),
                        ],
                        Stroke::new(1.2_f32, BRANCH),
                    ));
                    ui.painter().add(egui::Shape::line(
                        vec![
                            c + egui::vec2(1.0, -2.0),
                            c + egui::vec2(4.0, 1.0),
                            c + egui::vec2(1.0, 4.0),
                        ],
                        Stroke::new(1.2_f32, BRANCH),
                    ));
                    ui.label(RichText::new("若被打断").size(10.5).color(BRANCH));
                }
                DetailKind::Note => {
                    ui.label(RichText::new("·").size(11.0).color(MUTED));
                }
            }
            rich.inline_parts(ui, &detail.text, false, streaming);
        });
    }
}

/// Returns the 0-based step whose node was clicked.
pub(super) fn board(
    ui: &mut egui::Ui,
    rich: &Renderer,
    plan: &Plan,
    progress: Option<usize>,
    streaming: bool,
) -> Option<usize> {
    let mut clicked = None;
    if let Some(headline) = &plan.headline {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 9.0;
            let (bar, _) = ui.allocate_exact_size(egui::vec2(3.0, 24.0), Sense::hover());
            ui.painter()
                .rect_filled(bar.shrink2(egui::vec2(0.0, 3.0)), 2, ACCENT);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(3.0, 3.0);
                ui.spacing_mut().interact_size.y = 24.0;
                rich.inline_parts(ui, headline, true, streaming);
            });
        });
        ui.add_space(6.0);
    }
    for line in &plan.intro {
        rich.draw(ui, line, streaming);
    }
    // A timeline: one node per step on a shared rail, no box around a step.
    let mut previous: Option<egui::Pos2> = None;
    ui.spacing_mut().item_spacing.y = 2.0;
    for (index, step) in plan.steps.iter().enumerate() {
        let done = progress.is_some_and(|current| index < current);
        let current = progress == Some(index);
        let row = egui::Frame::new()
            .fill(if current {
                ACCENT.gamma_multiply(0.10)
            } else {
                Color32::TRANSPARENT
            })
            .corner_radius(9)
            .inner_margin(egui::Margin::symmetric(7, 5))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 9.0;
                    // A lone un-numbered action (a quick answer) needs no rail.
                    let bare = step.number.is_none() && progress.is_none();
                    let center = if bare {
                        ui.cursor().left_top()
                    } else {
                        let sense = if progress.is_some() {
                            Sense::click()
                        } else {
                            Sense::hover()
                        };
                        let (rect, response) =
                            ui.allocate_exact_size(egui::vec2(20.0, 24.0), sense);
                        let center = rect.center();
                        let hovered = progress.is_some() && response.hovered();
                        if current {
                            ui.painter().circle_filled(center, 9.5, ACCENT);
                        } else if done {
                            ui.painter()
                                .circle_filled(center, 9.5, DONE.gamma_multiply(0.16));
                        } else {
                            ui.painter().circle_filled(center, 9.5, super::BASE);
                            ui.painter().circle_stroke(
                                center,
                                9.0,
                                Stroke::new(1.0_f32, if hovered { ACCENT } else { LINE }),
                            );
                        }
                        if done {
                            ui.painter().add(egui::Shape::line(
                                vec![
                                    center + egui::vec2(-4.0, 0.0),
                                    center + egui::vec2(-1.2, 3.0),
                                    center + egui::vec2(4.0, -3.0),
                                ],
                                Stroke::new(1.5_f32, DONE),
                            ));
                        } else if let Some(number) = step.number {
                            ui.painter().text(
                                center,
                                egui::Align2::CENTER_CENTER,
                                number.to_string(),
                                FontId::monospace(10.5),
                                if current { super::BASE } else { MUTED },
                            );
                        } else {
                            ui.painter().circle_filled(
                                center,
                                2.5,
                                if current { super::BASE } else { ACCENT },
                            );
                        }
                        if progress.is_some() {
                            let response = response
                                .on_hover_text("设为当前步骤")
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            if response.clicked() {
                                clicked = Some(index);
                            }
                        }
                        center
                    };
                    ui.scope(|ui| {
                        if done {
                            ui.multiply_opacity(0.5);
                        }
                        step_line(ui, rich, step, current, streaming);
                    });
                    center
                })
                .inner
            });
        let center = row.inner;
        if let Some(above) = previous.filter(|_| step.number.is_some() || progress.is_some()) {
            ui.painter().line_segment(
                [
                    above + egui::vec2(0.0, 11.5),
                    center - egui::vec2(0.0, 11.5),
                ],
                Stroke::new(1.0_f32, LINE),
            );
        }
        previous = Some(center);
    }
    if !plan.notes.is_empty() {
        ui.add_space(6.0);
        ui.scope(|ui| {
            ui.multiply_opacity(0.75);
            for note in &plan.notes {
                rich.draw(ui, note, streaming);
            }
        });
    }
    clicked
}

/// Pinned above the chat: the one step to perform now. Returns a new current
/// step when the player moves it by hand.
pub(super) fn now_banner(
    ui: &mut egui::Ui,
    rich: &Renderer,
    plan: &Plan,
    current: usize,
) -> Option<usize> {
    let total = plan.steps.len();
    let mut moved = None;
    egui::Frame::new()
        .fill(Color32::from_rgb(27, 32, 48))
        .corner_radius(12)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let done = current >= total;
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(if done { "路线已走完" } else { "现在做" })
                        .size(11.0)
                        .color(if done { DONE } else { ACCENT }),
                );
                ui.label(
                    RichText::new(format!(
                        "{} / {total}",
                        current.min(total) + usize::from(!done)
                    ))
                    .font(FontId::monospace(10.5))
                    .color(MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if nav_button(ui, true, "下一步", current < total).clicked() {
                        moved = Some(current + 1);
                    }
                    if nav_button(ui, false, "上一步", current > 0).clicked() {
                        moved = Some(current - 1);
                    }
                });
            });
            if let Some(step) = plan.steps.get(current) {
                ui.add_space(4.0);
                // The one line that must be readable at a glance.
                ui.scope(|ui| {
                    ui.style_mut().override_font_id = Some(FontId::proportional(15.0));
                    step_line(ui, rich, step, true, false);
                });
            }
            // One segment per step, so the remaining length is countable.
            ui.add_space(7.0);
            let (bar, _) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), 3.0), Sense::hover());
            let gap = if total <= 24 { 3.0 } else { 0.0 };
            let width = (bar.width() - gap * total.saturating_sub(1) as f32) / total.max(1) as f32;
            for index in 0..total {
                let left = bar.left() + index as f32 * (width + gap);
                let segment = egui::Rect::from_min_size(
                    egui::pos2(left, bar.top()),
                    egui::vec2(width.max(1.0), bar.height()),
                );
                let color = if index < current {
                    DONE.gamma_multiply(0.75)
                } else if index == current {
                    ACCENT
                } else {
                    LINE
                };
                ui.painter().rect_filled(segment, 2, color);
            }
        });
    moved
}

fn nav_button(ui: &mut egui::Ui, forward: bool, hint: &str, enabled: bool) -> egui::Response {
    ui.add_enabled_ui(enabled, |ui| {
        let (rect, response) = ui.allocate_exact_size(egui::vec2(24.0, 20.0), Sense::click());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, hint));
        if response.hovered() && enabled {
            ui.painter()
                .rect_filled(rect, 6, Color32::from_rgb(45, 53, 78));
        }
        let c = rect.center();
        let x = if forward { 2.5 } else { -2.5 };
        ui.painter().add(egui::Shape::line(
            vec![
                c + egui::vec2(-x, -4.5),
                c + egui::vec2(x, 0.0),
                c + egui::vec2(-x, 4.5),
            ],
            Stroke::new(1.4_f32, if enabled { TEXT } else { LINE }),
        ));
        response
            .on_hover_text(hint)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
    })
    .inner
}
