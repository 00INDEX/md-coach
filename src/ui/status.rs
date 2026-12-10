//! Compact, resolution-independent status artwork and presentation.

use super::{elapsed, Generation, GenerationPhase, Stage, View, MUTED};
use eframe::egui::{self, Color32, FontId, Pos2, Rect, Sense, Shape, Stroke};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Offline,
    Outside,
    Unreadable,
    Duel,
    Learning,
    Connecting,
    Thinking,
    Writing,
    Searching,
    Finishing,
    Stopped,
    Failed,
}

impl State {
    fn game(view: &View) -> Self {
        if !view.game_running {
            Self::Offline
        } else if view.read_error.is_some() {
            Self::Unreadable
        } else if view.active {
            Self::Duel
        } else {
            Self::Outside
        }
    }

    fn activity(view: &View) -> Option<Self> {
        if view.stage != Stage::Waiting
            && view
                .generation
                .as_ref()
                .is_some_and(|g| g.phase == GenerationPhase::Stopped)
        {
            return Some(Self::Stopped);
        }
        match view.stage {
            Stage::Learning => Some(Self::Learning),
            Stage::Answering => Some(Self::phase(view.generation.as_ref())),
            Stage::Error => Some(Self::Failed),
            Stage::Ready => view
                .generation
                .as_ref()
                .filter(|g| g.phase == GenerationPhase::Stopped)
                .map(|_| Self::Stopped),
            Stage::Waiting => None,
        }
    }

    fn phase(generation: Option<&Generation>) -> Self {
        match generation
            .map(|g| g.phase)
            .unwrap_or(GenerationPhase::Connecting)
        {
            GenerationPhase::Connecting => Self::Connecting,
            GenerationPhase::Thinking => Self::Thinking,
            GenerationPhase::Searching => Self::Searching,
            GenerationPhase::Writing => Self::Writing,
            GenerationPhase::Finishing => Self::Finishing,
            GenerationPhase::Stopped => Self::Stopped,
            GenerationPhase::Failed => Self::Failed,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Offline => "游戏未运行",
            Self::Outside => "对局外",
            Self::Unreadable => "状态未知",
            Self::Duel => "对局中",
            Self::Learning => "正在分析卡组",
            Self::Connecting => GenerationPhase::Connecting.label(),
            Self::Thinking => GenerationPhase::Thinking.label(),
            Self::Writing => GenerationPhase::Writing.label(),
            Self::Searching => GenerationPhase::Searching.label(),
            Self::Finishing => GenerationPhase::Finishing.label(),
            Self::Stopped => GenerationPhase::Stopped.label(),
            Self::Failed => GenerationPhase::Failed.label(),
        }
    }

    fn color(self) -> Color32 {
        match self {
            Self::Offline | Self::Stopped => Color32::from_rgb(140, 149, 168),
            Self::Outside => Color32::from_rgb(141, 172, 204),
            Self::Unreadable => Color32::from_rgb(229, 187, 122),
            Self::Duel => Color32::from_rgb(120, 201, 166),
            Self::Learning => Color32::from_rgb(192, 163, 238),
            Self::Connecting | Self::Thinking => Color32::from_rgb(163, 177, 242),
            Self::Writing => Color32::from_rgb(125, 192, 227),
            Self::Searching => Color32::from_rgb(229, 187, 122),
            Self::Finishing => Color32::from_rgb(132, 198, 180),
            Self::Failed => Color32::from_rgb(225, 144, 153),
        }
    }

    fn animated(self) -> bool {
        matches!(
            self,
            Self::Learning
                | Self::Connecting
                | Self::Thinking
                | Self::Writing
                | Self::Searching
                | Self::Finishing
        )
    }
}

pub(super) fn strip(ui: &mut egui::Ui, view: &View) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 7.0;
        chip(ui, State::game(view));
        if let Some(activity) = State::activity(view) {
            chip(ui, activity);
            if activity.animated() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(elapsed(view.generation.as_ref()))
                            .font(FontId::monospace(10.0))
                            .color(MUTED),
                    );
                });
            }
        }
    });
}

fn chip(ui: &mut egui::Ui, state: State) {
    let color = state.color();
    let label =
        ui.painter()
            .layout_no_wrap(state.label().into(), FontId::proportional(10.5), color);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(label.size().x + 36.0, 26.0), Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, state.label()));
    ui.painter()
        .rect_filled(rect, 8, color.gamma_multiply(0.075));
    ui.painter().rect_stroke(
        rect.shrink(0.5),
        8,
        Stroke::new(1.0_f32, color.gamma_multiply(0.14)),
        egui::StrokeKind::Inside,
    );
    icon(ui, state, rect.left_center() + egui::vec2(15.0, 0.0));
    ui.painter().galley(
        rect.left_center() + egui::vec2(28.0, -label.size().y * 0.5),
        label,
        color,
    );
}

pub(super) fn generation_icon(ui: &mut egui::Ui, generation: Option<&Generation>) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), Sense::hover());
    icon(ui, State::phase(generation), rect.center());
}

fn icon(ui: &egui::Ui, state: State, center: Pos2) {
    let painter = ui.painter();
    let color = state.color();
    let stroke = Stroke::new(1.25_f32, color);
    let p = |x, y| center + egui::vec2(x, y);
    let line = |a, b| {
        painter.line_segment([a, b], stroke);
    };
    let path = |points| {
        painter.add(Shape::line(points, stroke));
    };
    let outline = |rect: Rect, radius| {
        painter.rect_stroke(rect, radius, stroke, egui::StrokeKind::Middle);
    };
    let time = ui.ctx().input(|i| i.time) as f32;
    let glow = 0.62 + 0.38 * (time * 2.8).sin().abs();
    if state.animated() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(50));
    }
    match state {
        State::Offline => {
            outline(Rect::from_min_max(p(-6.0, -5.0), p(6.0, 3.0)), 2);
            line(p(0.0, 3.0), p(0.0, 6.0));
            line(p(-3.0, 6.0), p(3.0, 6.0));
            line(p(-2.0, -3.0), p(2.0, 1.0));
            line(p(2.0, -3.0), p(-2.0, 1.0));
        }
        State::Outside => {
            path(vec![p(-5.0, 6.0), p(-5.0, -5.0), p(1.0, -5.0)]);
            path(vec![
                p(1.0, -6.0),
                p(5.0, -4.0),
                p(5.0, 5.0),
                p(1.0, 6.0),
                p(1.0, -6.0),
            ]);
            painter.circle_filled(p(3.0, 0.0), 0.7, color);
            line(p(-7.0, 6.0), p(-1.0, 6.0));
        }
        State::Duel => {
            path(vec![p(-5.0, -6.0), p(-5.0, -3.0), p(4.0, 6.0)]);
            path(vec![p(-5.0, -6.0), p(-2.0, -5.0), p(6.0, 3.0)]);
            line(p(1.0, 6.0), p(6.0, 1.0));
            path(vec![p(5.0, -6.0), p(5.0, -3.0), p(1.0, 1.0)]);
            path(vec![p(5.0, -6.0), p(2.0, -5.0), p(-6.0, 3.0)]);
            line(p(-1.0, 6.0), p(-6.0, 1.0));
            line(p(-4.0, 6.0), p(-1.0, 3.0));
        }
        State::Learning => {
            path(vec![p(-2.0, -6.0), p(-6.0, -5.0), p(-5.0, 4.0)]);
            outline(Rect::from_min_max(p(-3.0, -3.0), p(4.0, 6.0)), 1);
            line(p(-1.0, 2.0), p(2.0, 2.0));
            super::sparkle(painter, p(5.0, -5.0), 2.5, color.gamma_multiply(glow));
        }
        State::Connecting => {
            let rotation = time * 1.8;
            for offset in [0.0, std::f32::consts::PI] {
                path(
                    (0..16)
                        .map(|i| {
                            let angle = rotation + offset + i as f32 * 0.11;
                            p(angle.cos() * 5.5, angle.sin() * 5.5)
                        })
                        .collect(),
                );
            }
        }
        State::Thinking => {
            painter.circle_stroke(center, 2.4, stroke);
            for i in 0..3 {
                let angle = time * 0.75 + i as f32 * std::f32::consts::TAU / 3.0;
                painter.circle_filled(p(angle.cos() * 6.0, angle.sin() * 6.0), 1.25, color);
            }
        }
        State::Writing => {
            path(vec![
                p(-5.0, 4.0),
                p(-4.0, 0.0),
                p(3.0, -6.0),
                p(6.0, -3.0),
                p(-1.0, 3.0),
                p(-5.0, 4.0),
            ]);
            line(p(1.0, -4.0), p(4.0, -1.0));
            painter.line_segment(
                [p(-5.0, 6.0), p(5.0, 6.0)],
                Stroke::new(1.25_f32, color.gamma_multiply(glow)),
            );
        }
        State::Searching => {
            painter.circle_stroke(p(-1.5, -1.5), 4.5, stroke);
            line(p(2.0, 2.0), p(6.0, 6.0));
            painter.circle_filled(
                p(-1.5 + (time * 2.0).sin() * 1.5, -1.5),
                0.9,
                color.gamma_multiply(glow),
            );
        }
        State::Finishing => {
            outline(Rect::from_min_max(p(-5.0, -6.0), p(5.0, 6.0)), 2);
            path(vec![p(-2.5, 0.0), p(-0.5, 2.0), p(3.0, -2.0)]);
        }
        State::Stopped => {
            painter.circle_stroke(center, 6.0, stroke);
            line(p(-2.0, -2.5), p(-2.0, 2.5));
            line(p(2.0, -2.5), p(2.0, 2.5));
        }
        State::Failed | State::Unreadable => {
            painter.circle_stroke(center, 6.0, stroke);
            line(p(0.0, -3.0), p(0.0, 0.5));
            painter.circle_filled(p(0.0, 3.0), 0.75, color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_presence_is_independent_of_generation_and_old_messages() {
        let mut view = View::default();
        assert_eq!(State::game(&view), State::Offline);
        view.game_running = true;
        assert_eq!(State::game(&view), State::Outside);
        view.read_error = Some("读取权限不足".into());
        assert_eq!(State::game(&view), State::Unreadable);
        view.read_error = None;
        view.active = true;
        view.stage = Stage::Learning;
        assert_eq!(State::game(&view), State::Duel);
        assert_eq!(State::activity(&view), Some(State::Learning));
        view.game_running = false;
        assert_eq!(State::game(&view), State::Offline);
        view.stage = Stage::Waiting;
        assert_eq!(State::activity(&view), None);
    }

    fn generation(phase: GenerationPhase) -> Generation {
        Generation {
            phase,
            started_at_unix_ms: 1,
            last_event_at_unix_ms: 1000,
            ended_at_unix_ms: None,
            answer_prefix: String::new(),
            first_text_at_unix_ms: None,
            text_updates: 0,
        }
    }

    #[test]
    fn activities_follow_streaming_phase_and_do_not_treat_cancellation_as_failure() {
        let mut view = View {
            game_running: true,
            active: true,
            stage: Stage::Answering,
            ..View::default()
        };
        for (phase, state) in [
            (GenerationPhase::Connecting, State::Connecting),
            (GenerationPhase::Thinking, State::Thinking),
            (GenerationPhase::Searching, State::Searching),
            (GenerationPhase::Writing, State::Writing),
            (GenerationPhase::Finishing, State::Finishing),
            (GenerationPhase::Stopped, State::Stopped),
            (GenerationPhase::Failed, State::Failed),
        ] {
            view.generation = Some(generation(phase));
            assert_eq!(State::activity(&view), Some(state));
            assert_eq!(State::game(&view), State::Duel);
        }
        view.stage = Stage::Learning;
        view.generation = Some(generation(GenerationPhase::Searching));
        assert_eq!(State::activity(&view), Some(State::Learning));
        view.stage = Stage::Error;
        view.generation = Some(generation(GenerationPhase::Stopped));
        assert_eq!(State::activity(&view), Some(State::Stopped));
        view.stage = Stage::Ready;
        view.generation = None;
        assert_eq!(State::activity(&view), None);
    }

    #[test]
    fn all_status_combinations_fit_the_minimum_window_width() {
        let ctx = egui::Context::default();
        super::super::configure(&ctx);
        // Exercise the same CJK metrics as the native Windows application.
        if let Some(bytes) = super::super::chinese_font_paths()
            .into_iter()
            .find_map(|path| std::fs::read(path).ok())
        {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("Chinese".into(), egui::FontData::from_owned(bytes).into());
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "Chinese".into());
            ctx.set_fonts(fonts);
        }
        for width in [320.0, 380.0, 520.0] {
            for stage in [
                Stage::Waiting,
                Stage::Learning,
                Stage::Answering,
                Stage::Ready,
                Stage::Error,
            ] {
                for phase in [
                    GenerationPhase::Connecting,
                    GenerationPhase::Thinking,
                    GenerationPhase::Searching,
                    GenerationPhase::Writing,
                    GenerationPhase::Finishing,
                    GenerationPhase::Stopped,
                    GenerationPhase::Failed,
                ] {
                    let view = View {
                        game_running: true,
                        active: true,
                        stage,
                        generation: Some(generation(phase)),
                        ..View::default()
                    };
                    // Bound elapsed display as in an actual timed request.
                    let mut view = view;
                    view.generation.as_mut().unwrap().ended_at_unix_ms = Some(900_000);
                    ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(Rect::from_min_size(
                                Pos2::ZERO,
                                egui::vec2(width, 620.0),
                            )),
                            ..Default::default()
                        },
                        |root| {
                            egui::CentralPanel::default()
                                .frame(
                                    egui::Frame::new()
                                        .inner_margin(egui::Margin::symmetric(16, 12)),
                                )
                                .show(root, |ui| {
                                    strip(ui, &view);
                                    assert!(
                                        ui.min_rect().right() <= width - 16.0 + 0.5,
                                        "status overflow: {width}, {stage:?}, {phase:?}"
                                    );
                                });
                        },
                    )
                    .textures_delta
                    .clear();
                }
            }
        }
    }
}
