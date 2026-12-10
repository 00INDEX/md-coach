//! Rich chat presentation; model references resolve against trusted local names.

use super::{
    references::{self, Inline, Zone},
    ACCENT, LINE, MUTED, TEXT,
};
use crate::catalog::{CardCatalog, CardText};
use eframe::egui::{self, Color32, FontId, Rect, RichText, Sense, Stroke};
use std::collections::BTreeMap;

// Optical alignment with the surrounding CJK text, shared by all references.
const REFERENCE_RISE: f32 = 2.0;

#[derive(Clone, Copy)]
struct ClickedCard {
    cid: u16,
    source: egui::Id,
    anchor: Rect,
    just_opened: bool,
}

fn detail_id() -> egui::Id {
    egui::Id::unique("clicked-card-detail")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CardKind {
    Monster,
    Spell,
    Trap,
    Unknown,
}

impl CardKind {
    fn of(card: &CardText) -> Self {
        // 魔法师 is a monster race, not a Spell Card. Inspect only the category.
        match card
            .types
            .trim_start()
            .strip_prefix('[')
            .and_then(|s| s.split(['|', ']']).next())
        {
            Some("怪兽") => Self::Monster,
            Some("魔法") => Self::Spell,
            Some("陷阱") => Self::Trap,
            _ => Self::Unknown,
        }
    }
    fn color(self) -> Color32 {
        match self {
            Self::Monster => Color32::from_rgb(231, 187, 120),
            Self::Spell => Color32::from_rgb(115, 203, 181),
            Self::Trap => Color32::from_rgb(211, 151, 204),
            Self::Unknown => MUTED,
        }
    }
}

pub struct Renderer {
    catalog: CardCatalog,
    by_name: BTreeMap<String, Option<u16>>,
    icons: [egui::TextureHandle; 3],
    zone_icons: BTreeMap<&'static str, egui::TextureHandle>,
}

impl Renderer {
    pub fn new(ctx: &egui::Context, catalog: CardCatalog) -> Result<Self, String> {
        let mut by_name = BTreeMap::new();
        for card in catalog.cards() {
            by_name
                .entry(card.display_name.clone())
                .and_modify(|id| *id = None)
                .or_insert(Some(card.base_cid));
        }
        let original =
            image::load_from_memory(include_bytes!("../../assets/icons/card-category.png"))
                .map_err(|_| "内置卡片图标无法读取".to_owned())?
                .to_rgba8();
        let icons = [CardKind::Monster, CardKind::Spell, CardKind::Trap].map(|kind| {
            let mut pixels = original.clone();
            if kind != CardKind::Monster {
                for pixel in pixels.pixels_mut() {
                    let [r, g, b, _] = pixel.0;
                    // Recolor only the gold frame, retaining the dark illustration
                    // panel, highlights, original alpha and line work.
                    if r > b.saturating_add(20) && g > b.saturating_add(15) {
                        let tint = kind.color();
                        let light = r as f32 / 255.0;
                        pixel.0[0] = (tint.r() as f32 * light) as u8;
                        pixel.0[1] = (tint.g() as f32 * light) as u8;
                        pixel.0[2] = (tint.b() as f32 * light) as u8;
                    }
                }
            }
            ctx.load_texture(
                format!("card-category-{kind:?}"),
                egui::ColorImage::from_rgba_unmultiplied(
                    [pixels.width() as usize, pixels.height() as usize],
                    pixels.as_raw(),
                ),
                egui::TextureOptions::LINEAR,
            )
        });
        let mut zone_icons = BTreeMap::new();
        for (key, bytes) in [
            (
                "graveyard",
                include_bytes!("../../assets/icons/graveyard.png").as_slice(),
            ),
            (
                "banished",
                include_bytes!("../../assets/icons/banished.png").as_slice(),
            ),
            (
                "extra",
                include_bytes!("../../assets/icons/extra.png").as_slice(),
            ),
            (
                "hand",
                include_bytes!("../../assets/icons/hand.png").as_slice(),
            ),
            (
                "deck",
                include_bytes!("../../assets/icons/deck.png").as_slice(),
            ),
        ] {
            let pixels = image::load_from_memory(bytes)
                .map_err(|_| "内置位置图标无法读取".to_owned())?
                .to_rgba8();
            zone_icons.insert(
                key,
                ctx.load_texture(
                    format!("zone-{key}"),
                    egui::ColorImage::from_rgba_unmultiplied(
                        [pixels.width() as usize, pixels.height() as usize],
                        pixels.as_raw(),
                    ),
                    egui::TextureOptions::LINEAR,
                ),
            );
        }
        Ok(Self {
            catalog,
            by_name,
            icons,
            zone_icons,
        })
    }

    fn resolve(&self, name: &str) -> Option<&CardText> {
        self.by_name
            .get(name)
            .copied()
            .flatten()
            .and_then(|cid| self.catalog.lookup_base(cid))
    }

    pub fn draw(&self, ui: &mut egui::Ui, text: &str, streaming: bool) {
        let mut code_block = false;
        for (index, line) in text.split('\n').enumerate() {
            if line.trim_start().starts_with("```") {
                code_block = !code_block;
                continue;
            }
            if line.trim().is_empty() {
                ui.add_space(5.0);
                continue;
            }
            if code_block {
                ui.add(
                    egui::Label::new(RichText::new(line).monospace().size(11.5))
                        .wrap()
                        .selectable(true),
                );
                continue;
            }
            let heading = line.starts_with('#');
            let content = if heading {
                line.trim_start_matches('#').trim_start()
            } else {
                line.trim_start()
            };
            if heading && index != 0 {
                ui.add_space(6.0);
            }
            let (marker, content) = if let Some((number, rest)) =
                content.split_once(". ").filter(|(n, _)| {
                    !n.is_empty() && n.len() <= 2 && n.bytes().all(|b| b.is_ascii_digit())
                }) {
                (Some(number), rest)
            } else if let Some(rest) = content
                .strip_prefix("- ")
                .or_else(|| content.strip_prefix("* "))
            {
                (Some("•"), rest)
            } else {
                (None, content)
            };
            if let Some(marker) = marker {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(18.0, 24.0), Sense::hover());
                    if marker != "•" {
                        ui.painter().rect_filled(
                            rect.shrink2(egui::vec2(0.0, 3.0)),
                            5,
                            ACCENT.gamma_multiply(0.08),
                        );
                    }
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        marker,
                        FontId::monospace(10.5),
                        MUTED,
                    );
                    ui.vertical(|ui| self.inline(ui, content, heading, streaming));
                });
                ui.add_space(3.0);
            } else {
                self.inline(ui, content, heading, streaming);
            }
        }
    }

    fn inline(&self, ui: &mut egui::Ui, text: &str, heading: bool, streaming: bool) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(2.5, 3.0);
            ui.spacing_mut().interact_size.y = 24.0;
            self.inline_parts(ui, text, heading, streaming);
        });
    }

    /// Emit one line's text, card chips and zone chips into the caller's own
    /// wrapping layout, so other widgets can share the row.
    pub(super) fn inline_parts(
        &self,
        ui: &mut egui::Ui,
        text: &str,
        heading: bool,
        streaming: bool,
    ) {
        {
            for part in references::parse(text, streaming) {
                match part {
                    Inline::Text(text) => plain(ui, text, heading, false),
                    Inline::Strong(text) => plain(ui, text, true, false),
                    Inline::Code(text) => plain(ui, text, false, true),
                    Inline::Card(name) => {
                        if let Some(card) = self.resolve(name) {
                            self.card(ui, card);
                        } else {
                            // Unknown/ambiguous names remain readable, without inventing type or effect.
                            plain(ui, name, heading, false);
                        }
                    }
                    Inline::Zone(zone) => self.zone(ui, zone),
                    Inline::Link { label, url } => {
                        ui.hyperlink_to(RichText::new(label).size(12.0).color(ACCENT), url);
                    }
                }
            }
        }
    }

    fn card(&self, ui: &mut egui::Ui, card: &CardText) {
        let kind = CardKind::of(card);
        let color = kind.color();
        let size = text_size(ui);
        let mut job = egui::text::LayoutJob::simple_singleline(
            card.display_name.clone(),
            FontId::proportional(size - 0.5),
            color,
        );
        job.wrap.max_width = (ui.available_width() - 30.0).max(24.0);
        job.wrap.max_rows = 1;
        job.wrap.break_anywhere = true;
        let label = ui.fonts_mut(|fonts| fonts.layout_job(job));
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(label.size().x + 30.0, 24.0), Sense::click());
        let rect = rect.translate(egui::vec2(0.0, -REFERENCE_RISE));
        // A quiet tint at rest; the outline appears only as hover feedback, so
        // a screen full of card names does not compete with the step itself.
        ui.painter().rect_filled(
            rect,
            6,
            color.gamma_multiply(if response.hovered() { 0.15 } else { 0.08 }),
        );
        if response.hovered() {
            ui.painter().rect_stroke(
                rect.shrink(0.5),
                6,
                Stroke::new(1.0_f32, color.gamma_multiply(0.5)),
                egui::StrokeKind::Inside,
            );
        }
        let index = match kind {
            CardKind::Monster | CardKind::Unknown => 0,
            CardKind::Spell => 1,
            CardKind::Trap => 2,
        };
        ui.painter().image(
            self.icons[index].id(),
            Rect::from_center_size(
                rect.left_center() + egui::vec2(12.0, 0.0),
                egui::vec2(14.0, 17.0),
            ),
            Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            if kind == CardKind::Unknown {
                MUTED
            } else {
                Color32::WHITE
            },
        );
        ui.painter().galley(
            rect.left_center() + egui::vec2(23.0, -label.size().y * 0.5),
            label,
            color,
        );
        response
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &card.display_name));
        if response.clicked() {
            ui.ctx().data_mut(|data| {
                if data
                    .get_temp::<ClickedCard>(detail_id())
                    .is_some_and(|open| open.source == response.id)
                {
                    data.remove::<ClickedCard>(detail_id());
                } else {
                    data.insert_temp(
                        detail_id(),
                        ClickedCard {
                            cid: card.base_cid,
                            source: response.id,
                            anchor: rect,
                            just_opened: true,
                        },
                    );
                }
            });
        }
        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        if ui
            .ctx()
            .data(|data| data.get_temp::<ClickedCard>(detail_id()))
            .is_none()
        {
            response.on_hover_ui(|ui| {
                self.card_details(ui, card, false);
            });
        }
    }

    fn card_details(&self, ui: &mut egui::Ui, card: &CardText, closable: bool) -> bool {
        let mut close = false;
        ui.set_max_width(340.0);
        ui.horizontal_top(|ui| {
            let width = (ui.available_width() - if closable { 28.0 } else { 0.0 }).max(40.0);
            ui.allocate_ui(egui::vec2(width, 0.0), |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&card.display_name)
                            .size(13.0)
                            .color(CardKind::of(card).color()),
                    )
                    .wrap(),
                );
            });
            if closable {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = ui
                        .add(
                            egui::Button::new(RichText::new("×").size(16.0).color(MUTED))
                                .frame(false),
                        )
                        .clicked();
                });
            }
        });
        ui.label(RichText::new(&card.types).size(10.5).color(MUTED));
        ui.add_space(4.0);
        if !card.pdesc.is_empty() {
            ui.add(
                egui::Label::new(RichText::new(&card.pdesc).size(12.0))
                    .wrap()
                    .selectable(true),
            );
            ui.separator();
        }
        ui.add(
            egui::Label::new(RichText::new(&card.desc).size(12.0))
                .wrap()
                .selectable(true),
        );
        close
    }

    pub(super) fn has_clicked_card(&self, ctx: &egui::Context) -> bool {
        ctx.data(|data| data.get_temp::<ClickedCard>(detail_id()))
            .is_some()
    }

    pub(super) fn show_clicked_card(&self, ctx: &egui::Context) {
        let Some(mut opened) = ctx.data(|data| data.get_temp::<ClickedCard>(detail_id())) else {
            return;
        };
        let Some(card) = self.catalog.lookup_base(opened.cid) else {
            ctx.data_mut(|data| data.remove::<ClickedCard>(detail_id()));
            return;
        };
        let screen = ctx.content_rect().shrink(10.0);
        let width = (screen.width() - 24.0).clamp(160.0, 320.0);
        let position = egui::pos2(
            opened.anchor.left().clamp(
                screen.left(),
                (screen.right() - width - 24.0).max(screen.left()),
            ),
            opened.anchor.bottom().min(screen.bottom() - 140.0) + 5.0,
        );
        let mut close = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        let panel = egui::Window::new("card-details")
            .id(detail_id().with("window"))
            .title_bar(false)
            .resizable(false)
            .collapsible(false)
            .movable(false)
            .order(egui::Order::Foreground)
            .fixed_pos(position)
            .default_width(width)
            .constrain_to(screen)
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(26, 29, 39))
                    .stroke(Stroke::new(1.0_f32, LINE))
                    .corner_radius(12)
                    .inner_margin(12),
            )
            .show(ctx, |ui| {
                ui.set_width(width);
                egui::ScrollArea::vertical()
                    .max_height((screen.height() - 70.0).clamp(100.0, 360.0))
                    .show(ui, |ui| {
                        close |= self.card_details(ui, card, true);
                    });
            });
        close |=
            !opened.just_opened && panel.is_some_and(|panel| panel.response.clicked_elsewhere());
        ctx.data_mut(|data| {
            if close {
                data.remove::<ClickedCard>(detail_id());
            } else {
                opened.just_opened = false;
                data.insert_temp(detail_id(), opened);
            }
        });
    }

    fn zone(&self, ui: &mut egui::Ui, zone: Zone) {
        let text = format!("{}{}", zone.owner, zone.label);
        let label = ui
            .painter()
            .layout_no_wrap(text.clone(), FontId::proportional(11.5), MUTED);
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(label.size().x + 18.0, 24.0), Sense::hover());
        let rect = rect.translate(egui::vec2(0.0, -REFERENCE_RISE));
        if let Some(icon) = self.zone_icons.get(zone.key) {
            ui.painter().image(
                icon.id(),
                Rect::from_center_size(
                    rect.left_center() + egui::vec2(7.0, 0.0),
                    egui::vec2(13.0, 13.0),
                ),
                Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                MUTED,
            );
        }
        ui.painter().galley(
            rect.left_center() + egui::vec2(16.0, -label.size().y * 0.5),
            label,
            MUTED,
        );
        ui.painter().line_segment(
            [
                rect.left_bottom() + egui::vec2(16.0, -3.0),
                rect.right_bottom() - egui::vec2(0.0, 3.0),
            ],
            Stroke::new(1.0_f32, LINE),
        );
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &text));
    }
}

/// Body size of the surrounding scope: a caller may enlarge one line (the
/// pinned current step) through the scope's font override.
pub(super) fn text_size(ui: &egui::Ui) -> f32 {
    ui.style()
        .override_font_id
        .as_ref()
        .map_or(12.5, |font| font.size)
}

fn plain(ui: &mut egui::Ui, text: &str, emphasis: bool, code: bool) {
    let mut job = egui::text::LayoutJob::default();
    job.append(
        text,
        0.0,
        egui::TextFormat {
            font_id: if code {
                FontId::monospace(11.5)
            } else {
                FontId::proportional(text_size(ui))
            },
            color: if emphasis {
                Color32::from_rgb(240, 242, 249)
            } else {
                TEXT
            },
            // Center natural font metrics within the same row as the 24-point
            // chips. Forcing glyph line_height to 24 pins glyphs to the top while
            // the custom chips center theirs, which makes the chips look sunken.
            line_height: None,
            valign: egui::Align::Center,
            background: if code {
                LINE.gamma_multiply(0.5)
            } else {
                Color32::TRANSPARENT
            },
            ..Default::default()
        },
    );
    ui.add(egui::Label::new(job).wrap().selectable(true));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_type_and_exact_name_control_badge_identity() {
        let catalog = CardCatalog::from_json_str(
            r#"{
            "1":{"cid":1,"cn_name":"魔法师怪兽","text":{"types":"[怪兽|效果] 魔法师/暗"}},
            "2":{"cid":2,"cn_name":"魔法","text":{"types":"[魔法]"}},
            "3":{"cid":3,"cn_name":"陷阱","text":{"types":"[陷阱]"}},
            "4":{"cid":4,"cn_name":"重名"},"5":{"cid":5,"cn_name":"重名"}
        }"#,
        )
        .unwrap();
        let renderer = Renderer::new(&egui::Context::default(), catalog).unwrap();
        assert_eq!(
            CardKind::of(renderer.resolve("魔法师怪兽").unwrap()),
            CardKind::Monster
        );
        assert_eq!(
            CardKind::of(renderer.resolve("魔法").unwrap()),
            CardKind::Spell
        );
        assert_eq!(
            CardKind::of(renderer.resolve("陷阱").unwrap()),
            CardKind::Trap
        );
        assert!(renderer.resolve("重名").is_none());
        assert!(renderer.resolve("模型编的卡").is_none());
        assert!(renderer.resolve("魔法师").is_none());
    }

    fn fixture() -> (egui::Context, Renderer) {
        let ctx = egui::Context::default();
        super::super::configure(&ctx);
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
        let catalog = CardCatalog::from_json_str(r#"{
            "1":{"cid":1,"cn_name":"灰流丽","text":{"types":"[怪兽|效果|调整] 不死/炎","desc":"卡牌效果说明"}},
            "2":{"cid":2,"cn_name":"死者苏生","text":{"types":"[魔法]","desc":"卡牌效果说明"}},
            "3":{"cid":3,"cn_name":"无限泡影","text":{"types":"[陷阱]","desc":"卡牌效果说明"}},
            "4":{"cid":4,"cn_name":"测试用的一张名字非常非常非常非常非常非常非常长的卡片","text":{"types":"[怪兽]"}}
        }"#).unwrap();
        let renderer = Renderer::new(&ctx, catalog).unwrap();
        (ctx, renderer)
    }

    #[test]
    fn clicked_card_stays_open_and_dismisses_on_an_outside_click() {
        let (ctx, renderer) = fixture();
        let frame = |events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(380.0, 620.0),
                    )),
                    events,
                    ..Default::default()
                },
                |root| {
                    let ctx = &root.ctx().clone();
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(root, |ui| {
                            renderer.draw(ui, "[[card:灰流丽]]", false);
                        });
                    renderer.show_clicked_card(ctx);
                },
            )
            .textures_delta
            .clear();
        };
        for _ in 0..3 {
            frame(vec![]);
        }
        let click = |pos| {
            for pressed in [true, false] {
                frame(vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ]);
            }
        };
        click(egui::pos2(25.0, 12.0));
        assert_eq!(
            ctx.data(|data| data.get_temp::<ClickedCard>(detail_id()))
                .unwrap()
                .cid,
            1
        );
        frame(vec![]);
        assert!(ctx
            .data(|data| data.get_temp::<ClickedCard>(detail_id()))
            .is_some());
        click(egui::pos2(350.0, 550.0));
        assert!(ctx
            .data(|data| data.get_temp::<ClickedCard>(detail_id()))
            .is_none());
    }

    #[test]
    fn inline_cards_and_five_zones_wrap_without_overflow_at_narrow_widths() {
        let (ctx, renderer) = fixture();
        let text = "1. 发动[[card:死者苏生]]，选择[[zone:self.graveyard]]中的[[card:灰流丽]]。\n- [[card:无限泡影]]：[[zone:hand]] / [[zone:banished]] / [[zone:extra]] / [[zone:deck]]。\n[[card:测试用的一张名字非常非常非常非常非常非常非常长的卡片]]\n结束。";
        for width in [240.0, 288.0, 344.0, 484.0] {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 900.0),
                    )),
                    ..Default::default()
                },
                |root| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(root, |ui| {
                            renderer.draw(ui, text, false);
                            assert!(
                                ui.min_rect().right() <= width + 0.5,
                                "overflow at {width}: {:?}",
                                ui.min_rect()
                            );
                        });
                },
            )
            .textures_delta
            .clear();
        }
    }

    /// Optional developer visual fixture: renders the actual egui mesh and
    /// textures to a PNG, without creating a window, game session or model call.
    #[test]
    #[ignore = "exports an offline UI preview to a caller-selected temporary file"]
    fn export_chat_preview() {
        let target = std::env::var_os("MD_COACH_UI_PREVIEW").expect("set MD_COACH_UI_PREVIEW");
        let (ctx, renderer) = fixture();
        ctx.set_pixels_per_point(2.0);
        let mut view = crate::coach::controller::View {
            game_running: true,
            active: true,
            stage: crate::coach::controller::Stage::Ready,
            has_memory: true,
            ..Default::default()
        };
        view.messages.push(crate::coach::controller::ChatMessage {
            role: "user".into(),
            text: "帮我梳理下一步，并说明需要保留什么。".into(),
            at_unix_ms: 0,
        });
        view.messages.push(crate::coach::controller::ChatMessage {
            role: "assistant".into(),
            text: "**先处理当前威胁，再决定是否继续展开。**\n\n### 推荐动作\n1. 保留[[zone:self.hand]]中的[[card:灰流丽]]，等待对方关键检索。\n2. 检查[[zone:self.graveyard]]，确认[[card:死者苏生]]的可选对象。\n3. [[card:无限泡影]]留给关键怪兽效果。\n\n### 资源检查\n- [[zone:banished]]：暂不计入可用资源。\n- [[zone:extra]]与[[zone:deck]]：以当前剩余卡片为准。".into(),
            at_unix_ms: 0,
        });
        let mut settings = super::super::SettingsUi::new(Default::default(), vec![], None);
        let mut texture_updates = Vec::new();
        let mut last_frame = None;
        for _ in 0..3 {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(380.0, 700.0),
                    )),
                    ..Default::default()
                },
                |root| {
                    super::super::draw(
                        root,
                        &view,
                        &mut String::new(),
                        false,
                        true,
                        &mut settings,
                        &renderer,
                    );
                },
            );
            texture_updates.extend(
                output
                    .textures_delta
                    .set
                    .drain()
                    .flat_map(|(id, deltas)| deltas.into_iter().map(move |delta| (id, delta))),
            );
            last_frame = Some(output);
        }
        let output = last_frame.unwrap();
        rasterize(&ctx, output, texture_updates, 760, 1400)
            .save(target)
            .unwrap();
    }

    /// Same offline export for a tracked step plan: pinned current step,
    /// finished/current/upcoming cards, a branch line and the latency note.
    #[test]
    #[ignore = "exports an offline UI preview to a caller-selected temporary file"]
    fn export_plan_preview() {
        let target = std::env::var_os("MD_COACH_UI_PREVIEW").expect("set MD_COACH_UI_PREVIEW");
        let (ctx, renderer) = fixture();
        ctx.set_pixels_per_point(2.0);
        let mut view = crate::coach::controller::View {
            game_running: true,
            active: true,
            stage: crate::coach::controller::Stage::Ready,
            has_memory: true,
            ..Default::default()
        };
        for (role, text) in [
            ("user", "展开指导"),
            ("assistant", "**终场：[[card:灰流丽]]＋盖放[[card:无限泡影]]，2 个阻抗**\n1. 【召唤】[[card:灰流丽]]\n2. 【发动】[[card:死者苏生]]：特召[[zone:self.graveyard]]的[[card:灰流丽]]\n  ↳ 被[[card:无限泡影]]无效：改走第 4 步\n3. 【同调】[[card:测试用的一张名字非常非常非常非常非常非常非常长的卡片]]：素材[[card:灰流丽]]\n4. 【盖放】[[card:无限泡影]]\n5. 【结束】回合结束\n> 对方回合优先无效检索。"),
            ("user", "快速回答"),
            ("assistant", "【发动】[[card:灰流丽]]：无效这次检索\n这是对方当前的关键启动点。"),
        ] {
            view.messages.push(crate::coach::controller::ChatMessage {
                role: role.into(),
                text: text.into(),
                at_unix_ms: 0,
            });
        }
        view.plan = Some(crate::coach::controller::PlanProgress {
            message_index: 1,
            current: 1,
            total: 5,
        });
        view.last_latency = Some(crate::coach::controller::Latency {
            fast: true,
            total_ms: 6400,
            first_text_ms: Some(2100),
        });
        let mut settings = super::super::SettingsUi::new(Default::default(), vec![], None);
        // MD_COACH_UI_SCENE selects a variant: "streaming" shows a route that
        // is still being written, "settings" opens the settings panel.
        let scene = std::env::var("MD_COACH_UI_SCENE").unwrap_or_default();
        let mut busy = false;
        if scene == "streaming" {
            view.messages.truncate(1);
            view.plan = None;
            view.last_latency = None;
            view.stage = crate::coach::controller::Stage::Answering;
            let now = crate::timestamp_ms();
            view.generation = Some(crate::coach::controller::Generation {
                started_at_unix_ms: now.saturating_sub(3000),
                last_event_at_unix_ms: now,
                ended_at_unix_ms: None,
                phase: crate::coach::controller::GenerationPhase::Writing,
                answer_prefix: "**终场：[[card:灰流丽]]＋盖放[[card:无限泡影]]，2 个阻抗**\n1. 【召唤】[[card:灰流丽]]\n2. 【发动】[[card:死者苏生]]：特召[[zone:self.grave".into(),
                first_text_at_unix_ms: Some(now.saturating_sub(1000)),
                text_updates: 3,
            });
            busy = true;
        } else if scene == "settings" {
            settings.open = true;
            view.auto_quick_answer = true;
            view.guide_max_steps = Some(3);
        }
        let mut texture_updates = Vec::new();
        let mut last_frame = None;
        // Advance the clock between frames so the window fade-in has finished.
        for frame in 0..3 {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(f64::from(frame)),
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(380.0, 1000.0),
                    )),
                    ..Default::default()
                },
                |root| {
                    super::super::draw(
                        root,
                        &view,
                        &mut String::new(),
                        busy,
                        !busy,
                        &mut settings,
                        &renderer,
                    );
                },
            );
            texture_updates.extend(
                output
                    .textures_delta
                    .set
                    .drain()
                    .flat_map(|(id, deltas)| deltas.into_iter().map(move |delta| (id, delta))),
            );
            last_frame = Some(output);
        }
        let output = last_frame.unwrap();
        rasterize(&ctx, output, texture_updates, 760, 2000)
            .save(target)
            .unwrap();
    }

    fn rasterize(
        ctx: &egui::Context,
        output: egui::FullOutput,
        texture_updates: Vec<(egui::TextureId, egui::epaint::ImageDelta)>,
        width: u32,
        height: u32,
    ) -> image::RgbaImage {
        use egui::epaint::{ImageData, Primitive};
        let mut textures: BTreeMap<egui::TextureId, egui::ColorImage> = BTreeMap::new();
        for (id, delta) in texture_updates {
            let ImageData::Color(image) = delta.image;
            let pixels = (*image).clone();
            if let Some([x, y]) = delta.pos {
                let texture = textures.get_mut(&id).unwrap();
                let (width, texture_width) = (pixels.width(), texture.width());
                for row in 0..pixels.height() {
                    let start = (y + row) * texture_width + x;
                    texture.pixels_mut()[start..start + width]
                        .copy_from_slice(&pixels.pixels()[row * width..(row + 1) * width]);
                }
            } else {
                textures.insert(id, pixels);
            }
        }
        let scale = output.pixels_per_point;
        let primitives = ctx.tessellate(output.shapes, scale);
        let mut canvas =
            image::RgbaImage::from_pixel(width, height, image::Rgba([18, 20, 27, 255]));
        let cross = |a: egui::Vec2, b: egui::Vec2| a.x * b.y - a.y * b.x;
        for primitive in primitives {
            let Primitive::Mesh(mesh) = primitive.primitive else {
                continue;
            };
            let texture = &textures[&mesh.texture_id];
            let clip = primitive.clip_rect * scale;
            for triangle in mesh.indices.chunks_exact(3) {
                let a = mesh.vertices[triangle[0] as usize];
                let b = mesh.vertices[triangle[1] as usize];
                let c = mesh.vertices[triangle[2] as usize];
                let (pa, pb, pc) = (a.pos * scale, b.pos * scale, c.pos * scale);
                let area = cross(pb - pa, pc - pa);
                if area.abs() < 0.0001 {
                    continue;
                }
                let left = pa.x.min(pb.x).min(pc.x).max(clip.left()).max(0.0).floor() as u32;
                let right =
                    pa.x.max(pb.x)
                        .max(pc.x)
                        .min(clip.right())
                        .min(width as f32)
                        .ceil() as u32;
                let top = pa.y.min(pb.y).min(pc.y).max(clip.top()).max(0.0).floor() as u32;
                let bottom =
                    pa.y.max(pb.y)
                        .max(pc.y)
                        .min(clip.bottom())
                        .min(height as f32)
                        .ceil() as u32;
                for y in top..bottom {
                    for x in left..right {
                        let p = egui::pos2(x as f32 + 0.5, y as f32 + 0.5);
                        let wa = cross(pb - p, pc - p) / area;
                        let wb = cross(pc - p, pa - p) / area;
                        let wc = 1.0 - wa - wb;
                        if wa < -0.0001 || wb < -0.0001 || wc < -0.0001 {
                            continue;
                        }
                        let uv = a.uv.to_vec2() * wa + b.uv.to_vec2() * wb + c.uv.to_vec2() * wc;
                        let [tw, th] = texture.resolution();
                        let tx = ((uv.x * tw as f32) as usize).min(tw - 1);
                        let ty = ((uv.y * th as f32) as usize).min(th - 1);
                        let texel = texture.pixels()[ty * tw + tx].to_array();
                        let colors = [a.color.to_array(), b.color.to_array(), c.color.to_array()];
                        let mut source = [0.0; 4];
                        for i in 0..4 {
                            source[i] = (colors[0][i] as f32 * wa
                                + colors[1][i] as f32 * wb
                                + colors[2][i] as f32 * wc)
                                * texel[i] as f32
                                / 255.0;
                        }
                        let dest = canvas.get_pixel_mut(x, y);
                        for i in 0..3 {
                            dest.0[i] = (source[i] + dest.0[i] as f32 * (1.0 - source[3] / 255.0))
                                .clamp(0.0, 255.0) as u8;
                        }
                    }
                }
            }
        }
        canvas
    }
}
