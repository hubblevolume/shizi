//! Settings → 历史: the clipboard history, whether it is kept and for how long.

use super::{bare_button, card, label, minor, row, rule};
use crate::history::{self, Health, History, Item, DAYS};
use crate::icons::Glyph;
use crate::model::Settings;
use crate::theme::{self, Palette};
use crate::widgets;
use egui::text::{LayoutJob, TextFormat, TextWrapping};
use egui::{Align, Align2, CursorIcon, Layout, Rect, Sense, Stroke, StrokeKind, Ui, UiBuilder};

const ROW: f32 = 28.0;

#[derive(Default)]
pub struct HistoryPage {
    query: String,
    confirm_clear: bool,
    /// What the list shows, looked up again when the history or the words change.
    found: Option<Found>,
}

struct Found {
    revision: u64,
    query: String,
    items: Vec<Item>,
    total: usize,
}

impl HistoryPage {
    /// Escape, from the inside out. Returns whether there was something to leave.
    pub fn cancel(&mut self) -> bool {
        if std::mem::take(&mut self.confirm_clear) {
            return true;
        }
        let searching = !self.query.is_empty();
        self.query.clear();
        searching
    }

    fn look_up(&mut self, history: &History) {
        let revision = history.revision();
        let query = self.query.trim().to_lowercase();
        let current = self.found.as_ref();
        if current.is_some_and(|found| found.revision == revision && found.query == query) {
            return;
        }
        let mut items = history.items();
        let total = items.len();
        if !query.is_empty() {
            items.retain(|item| item.text.to_lowercase().contains(&query));
        }
        self.found = Some(Found {
            revision,
            query,
            items,
            total,
        });
    }

    /// Returns whether the settings changed, and the item to copy.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        settings: &mut Settings,
        history: &History,
        pal: &Palette,
    ) -> (bool, Option<u32>) {
        let mut changed = false;
        let health = history.health();
        card(ui, pal, 8, |ui| {
            changed |= super::toggle(
                ui,
                "记录剪贴板",
                "只记文字，加密后只存在这台 Mac，不联网",
                &mut settings.history,
                true,
                pal,
            );
            rule(ui, pal);
            row(
                ui,
                186.0,
                |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    label(ui, "保留时间", pal);
                    minor(ui, "到期自动删除，改短立即生效", pal);
                },
                |ui| {
                    let mut chosen = DAYS
                        .iter()
                        .position(|days| *days == settings.history_days)
                        .unwrap_or(1);
                    let names = ["1 天", "7 天", "30 天"];
                    if widgets::segmented(ui, "history-days", &mut chosen, &names, pal) {
                        settings.history_days = DAYS[chosen];
                        changed = true;
                    }
                },
            );
            rule(ui, pal);
            minor(
                ui,
                "跳过密码管理器、密码框、接力来的内容和明显的密钥。没有标记的密码认不出来，请手动删除。",
                pal,
            );
            match &health {
                Health::Refused(message) => {
                    rule(ui, pal);
                    let words = format!("{message}。新内容暂时只在内存里，退出后不保留");
                    row(
                        ui,
                        60.0,
                        |ui| {
                            minor(ui, words, pal);
                        },
                        |ui| {
                            if widgets::button(ui, "重试", false, pal).clicked() {
                                history.retry();
                            }
                        },
                    );
                }
                Health::Unreadable => {
                    rule(ui, pal);
                    minor(
                        ui,
                        "之前的历史文件解不开，已原样保留。新内容暂时只在内存里；点“清空历史”会删掉旧文件，重新开始。",
                        pal,
                    );
                }
                Health::Closed | Health::Ready => {}
            }
        });
        ui.add_space(12.0);
        self.look_up(history);
        let copy = card(ui, pal, 8, |ui| {
            self.head(ui, history, &health, pal);
            self.list(ui, history, settings.history, pal)
        });
        (changed, copy)
    }

    fn head(&mut self, ui: &mut Ui, history: &History, health: &Health, pal: &Palette) {
        if self.confirm_clear {
            minor(
                ui,
                "清空全部历史？磁盘上的文件和它的密钥也会删除，无法恢复。",
                pal,
            );
            ui.horizontal(|ui| {
                if widgets::button(ui, "取消", false, pal).clicked() {
                    self.confirm_clear = false;
                }
                if widgets::button(ui, "确认清空", true, pal).clicked() {
                    self.confirm_clear = false;
                    self.query.clear();
                    history.clear(crate::mac::clipboard_count());
                    self.look_up(history);
                }
            });
            return;
        }
        let total = self.found.as_ref().map_or(0, |found| found.total);
        let stuck = matches!(health, Health::Refused(_) | Health::Unreadable);
        let size = egui::vec2(ui.available_width(), 24.0);
        ui.allocate_ui_with_layout(size, Layout::right_to_left(Align::Center), |ui| {
            let clear = ui
                .add_enabled_ui(total > 0 || stuck, |ui| {
                    widgets::button(ui, "清空历史", false, pal)
                })
                .inner;
            if clear.clicked() {
                self.confirm_clear = true;
            }
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .desired_width(ui.available_width())
                    .hint_text(format!("搜索 {total} 条历史"))
                    .align(Align2::LEFT_CENTER)
                    .char_limit(100),
            );
            field
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, "搜索历史"));
        });
    }

    fn list(
        &mut self,
        ui: &mut Ui,
        history: &History,
        recording: bool,
        pal: &Palette,
    ) -> Option<u32> {
        let found = self.found.as_ref()?;
        ui.add_space(4.0);
        if found.items.is_empty() {
            let words = if found.total > 0 {
                "没有找到"
            } else if recording {
                "复制一段文字试试"
            } else {
                "打开“记录剪贴板”后，复制过的文字会出现在这里"
            };
            minor(ui, words, pal);
            return None;
        }
        ui.spacing_mut().item_spacing.y = 0.0;
        let now = history::now();
        let (mut copy, mut remove) = (None, None);
        for item in &found.items {
            let size = egui::vec2(ui.available_width(), ROW);
            let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
            if !ui.is_rect_visible(rect) {
                continue;
            }
            let chosen = line(ui, rect, &resp, item, now, pal);
            if chosen {
                remove = Some(item.number);
            } else if resp.clicked() {
                copy = Some(item.number);
            }
            resp.on_hover_text("点击拷贝");
        }
        if let Some(number) = remove {
            history.remove(number);
        }
        // “3 分钟前” moves on by itself.
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs(30));
        copy
    }
}

/// One item. Returns whether it is to be deleted.
fn line(
    ui: &mut Ui,
    rect: Rect,
    resp: &egui::Response,
    item: &Item,
    now: u64,
    pal: &Palette,
) -> bool {
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Button, true, format!("拷贝：{}", item.line))
    });
    let back = rect.expand2(egui::vec2(6.0, 0.0));
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        ui.painter()
            .rect_filled(back, theme::RADIUS_CONTROL, pal.hover_bg);
    }
    if resp.has_focus() {
        ui.painter().rect_stroke(
            back,
            theme::RADIUS_CONTROL,
            Stroke::new(1.5, pal.accent),
            StrokeKind::Inside,
        );
    }
    let slot = Rect::from_min_max(
        egui::pos2(rect.right() - 24.0, rect.center().y - 12.0),
        egui::pos2(rect.right(), rect.center().y + 12.0),
    );
    let when = ui.painter().text(
        egui::pos2(slot.left() - 6.0, rect.center().y),
        Align2::RIGHT_CENTER,
        ago(now, item.at),
        egui::FontId::proportional(theme::TEXT_CAPTION),
        pal.weak,
    );
    let mut job = LayoutJob::single_section(
        item.line.to_string(),
        TextFormat::simple(egui::FontId::proportional(theme::TEXT_LABEL), pal.text),
    );
    job.wrap = TextWrapping::truncate_at_width((when.left() - 12.0 - rect.left()).max(20.0));
    let galley = ui.painter().layout_job(job);
    let at = egui::pos2(rect.left(), rect.center().y - galley.size().y / 2.0);
    ui.painter().galley(at, galley, pal.text);
    let mut corner = ui.new_child(
        UiBuilder::new()
            .id_salt(("history-delete", item.number))
            .max_rect(slot),
    );
    // The crosses keep quiet until the pointer comes near one.
    let mut quiet = pal.clone();
    if !ui.rect_contains_pointer(slot) {
        quiet.text = pal.weak;
    }
    bare_button(&mut corner, Glyph::Close, "删除这条", true, "", &quiet)
}

fn ago(now: u64, at: u64) -> String {
    match now.saturating_sub(at) {
        0..60 => "刚刚".into(),
        s @ 60..3600 => format!("{} 分钟前", s / 60),
        s @ 3600..86400 => format!("{} 小时前", s / 3600),
        s => format!("{} 天前", s / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Shown {
        changed: bool,
        copy: Option<u32>,
        texts: Vec<(String, Rect)>,
    }

    impl Shown {
        fn at(&self, name: &str) -> egui::Pos2 {
            let hit = self.texts.iter().find(|text| text.0.starts_with(name));
            hit.unwrap_or_else(|| panic!("missing {name}: {:?}", self.texts))
                .1
                .center()
        }
        fn has(&self, name: &str) -> bool {
            self.texts.iter().any(|text| text.0.starts_with(name))
        }
    }

    struct Bench {
        ctx: egui::Context,
        page: HistoryPage,
        settings: Settings,
        history: History,
    }

    impl Bench {
        fn frame(&mut self, events: Vec<egui::Event>) -> Shown {
            let mut shown = (false, None);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(440.0, 700.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = self.ctx.run_ui(input, |ui| {
                let pal = theme::main_palette(ui.ctx());
                shown = self.page.show(ui, &mut self.settings, &self.history, &pal);
            });
            output.textures_delta.clear();
            let texts = output.shapes.iter().filter_map(|shape| match &shape.shape {
                egui::Shape::Text(t) => Some((
                    t.galley.text().to_owned(),
                    t.galley.rect.translate(t.pos.to_vec2()),
                )),
                _ => None,
            });
            Shown {
                changed: shown.0,
                copy: shown.1,
                texts: texts.collect(),
            }
        }

        fn click(&mut self, pos: egui::Pos2) -> Shown {
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            self.frame(vec![
                egui::Event::PointerMoved(pos),
                button(true),
                button(false),
            ])
        }
    }

    #[test]
    fn an_item_can_be_found_copied_and_deleted_and_clearing_asks_first() {
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let mut bench = Bench {
            ctx,
            page: HistoryPage::default(),
            settings: Settings::fresh(),
            history: History::sample(),
        };
        let history = bench.history.clone();
        let items = history.items();
        bench.frame(vec![]);
        let first = bench.frame(vec![]);
        assert!(!first.changed && first.copy.is_none());
        let second = &items[1];
        let start = |item: &Item| item.line.chars().take(6).collect::<String>();
        assert_eq!(
            bench.click(first.at(&start(second))).copy,
            Some(second.number)
        );

        // The cross at the end of its row deletes it and copies nothing.
        let row = first.at(&start(second)).y;
        let cross = egui::pos2(440.0 - 14.0 - 12.0, row);
        assert_eq!(bench.click(cross).copy, None);
        assert_eq!(history.items().len(), items.len() - 1);
        assert!(history.text(second.number).is_none());

        bench.page.query = "CARGO".into();
        let found = bench.frame(vec![]);
        assert!(found.has("cargo test") && !found.has(&start(&items[0])));
        assert!(bench.page.cancel() && !bench.page.cancel());

        let all = bench.frame(vec![]);
        bench.click(all.at("清空历史"));
        assert!(!history.items().is_empty(), "the first click only asks");
        let asked = bench.frame(vec![]);
        bench.click(asked.at("确认清空"));
        assert!(history.items().is_empty());

        // The switch and the days reach the settings.
        let page = bench.frame(vec![]);
        let days = bench.click(page.at("30 天"));
        assert!(days.changed && bench.settings.history_days == 30);
    }

    #[test]
    fn times_read_naturally() {
        let now = 1_000_000;
        for (age, words) in [
            (0, "刚刚"),
            (59, "刚刚"),
            (60, "1 分钟前"),
            (3599, "59 分钟前"),
            (3600, "1 小时前"),
            (86_399, "23 小时前"),
            (86_400, "1 天前"),
        ] {
            assert_eq!(ago(now, now - age), words);
        }
        assert_eq!(ago(now, now + 500), "刚刚");
    }
}
