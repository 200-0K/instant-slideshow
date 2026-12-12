//! The start screen: recent slideshows, and ways to open a new one.

use egui::text::{LayoutJob, TextFormat};
use egui::{Align, Color32, CornerRadius, FontId, Layout, RichText, Sense, UiBuilder, vec2};

use crate::collection::Sort;
use crate::store::{self, Session, Settings, SourceKind, State};

use super::Cmd;
use super::chrome::{BAR_HEIGHT, Icon, icon_atom, icon_button, paint_icon};

#[derive(Default)]
pub struct Picker {
    pub error: Option<String>,
    /// Show the top of the list on the next frame: the slideshow just left
    /// moved there.
    pub scroll_to_top: bool,
    /// The settings as last saved, while a change waits to be saved (the
    /// slide time, until its drag ends).
    unsaved: Option<Settings>,
}

impl Picker {
    pub fn ui(&mut self, ui: &mut egui::Ui, state: &mut State, out: &mut Vec<Cmd>, fullscreen: bool) {
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, CornerRadius::ZERO, Color32::from_gray(18));
        // A title bar to move the window by (unless fullscreen), with the
        // window buttons.
        let bar = egui::Rect::from_min_size(rect.min, vec2(rect.width(), BAR_HEIGHT));
        let bg = ui.interact(bar, egui::Id::unique("picker-drag"), Sense::click_and_drag());
        if bg.drag_started() && !fullscreen {
            out.push(Cmd::DragWindow);
        }
        if bg.double_clicked() {
            out.push(Cmd::Fullscreen);
        }
        ui.scope_builder(
            egui::UiBuilder::new().max_rect(bar.shrink2(vec2(10.0, 0.0))).layout(Layout::right_to_left(Align::Center)),
            |ui| {
                super::chrome::window_buttons(ui, out, fullscreen);
            },
        );

        let width = rect.width().min(720.0) - 48.0;
        let body = egui::Rect::from_center_size(
            egui::pos2(rect.center().x, rect.top() + BAR_HEIGHT + (rect.height() - BAR_HEIGHT) / 2.0),
            vec2(width, rect.height() - BAR_HEIGHT - 32.0),
        );
        ui.scope_builder(egui::UiBuilder::new().max_rect(body).layout(Layout::top_down(Align::Min)), |ui| {
            ui.add_space(8.0);
            ui.label(RichText::new("Instant Slideshow").size(26.0).color(Color32::from_gray(240)));
            ui.label(
                RichText::new("Open a folder, a picture, or a list of files — or drop one on this window.").color(Color32::from_gray(150)),
            );
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                for (icon, label, cmd) in [(Icon::Folder, "Open folder…", Cmd::PickFolder), (Icon::Picture, "Open file…", Cmd::PickFile)]
                {
                    let text = RichText::new(label).size(15.0);
                    if ui.add(egui::Button::new((icon_atom(icon), text)).min_size(vec2(150.0, 34.0))).clicked() {
                        out.push(cmd);
                    }
                }
            });
            ui.add_space(10.0);
            self.defaults(ui, state, out);
            ui.add_space(18.0);
            if state.recents.is_empty() {
                ui.label(RichText::new("Slideshows you open appear here, and continue where you left off.").color(Color32::from_gray(120)));
            } else {
                ui.label(RichText::new("Recent").size(17.0).color(Color32::from_gray(220)));
                ui.add_space(4.0);
                let mut list = egui::ScrollArea::vertical().auto_shrink([false, true]).max_height(ui.available_height() - 44.0);
                if std::mem::take(&mut self.scroll_to_top) {
                    list = list.vertical_scroll_offset(0.0);
                }
                list.show(ui, |ui| {
                    for (i, s) in state.recents.iter().enumerate() {
                        recent_row(ui, i, s, out);
                    }
                });
            }
            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                ui.label(
                    RichText::new(
                        "In a slideshow:   arrow keys step   Space pause   G jump   1 2 3 0 filter   Del delete   \
                         F11 fullscreen   Esc returns here",
                    )
                    .size(12.0)
                    .color(Color32::from_gray(100)),
                );
            });
        });
        if let Some(e) = &self.error {
            show_error(ui.ctx(), rect, width, e);
        }
    }

    /// How a folder or file opened here (or dropped, or named on the
    /// command line) plays.  A recent slideshow keeps its own settings.
    fn defaults(&mut self, ui: &mut egui::Ui, state: &mut State, out: &mut Vec<Cmd>) {
        const TIP: &str = "For folders and files you open or drop here. A recent slideshow keeps its own.";
        let st = &mut state.settings;
        let before = st.clone();
        let mut dragging = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Order").color(Color32::from_gray(150)));
            egui::ComboBox::from_id_salt("default-sort")
                .selected_text(st.sort.label(false))
                .show_ui(ui, |ui| {
                    for s in Sort::ALL {
                        ui.selectable_value(&mut st.sort, s, s.label(false));
                    }
                })
                .response
                .on_hover_text(TIP);
            ui.add_space(8.0);
            let time = ui
                .add(
                    egui::DragValue::new(&mut st.duration)
                        .range(store::MIN_DURATION..=store::MAX_DURATION)
                        .speed(0.2)
                        .custom_formatter(|v, _| store::trim_float(v))
                        .custom_parser(parse_seconds)
                        .suffix(" s")
                        .update_while_editing(false),
                )
                .on_hover_text("Seconds per slide: drag, or click and type");
            dragging = time.dragged();
            ui.label(RichText::new("per slide").color(Color32::from_gray(150)));
            ui.add_space(8.0);
            ui.checkbox(&mut st.recursive, "Include subfolders").on_hover_text(TIP);
            if cfg!(windows) {
                ui.checkbox(&mut st.include_cloud_files, "Include online-only files")
                    .on_hover_text("OneDrive and other cloud files not downloaded yet. Showing one downloads it.");
            }
        });
        // One save when a drag ends, not one per frame of it.
        if *st != before {
            self.unsaved.get_or_insert(before);
        }
        if !dragging && let Some(base) = self.unsaved.take() {
            out.push(Cmd::SaveSettings(base));
        }
    }
}

/// Seconds as typed into the slide time: "5", "5 s", "5s" or "2,5".
fn parse_seconds(text: &str) -> Option<f64> {
    text.trim().trim_end_matches(['s', 'S']).trim().replace(',', ".").parse().ok()
}

/// A message over the foot of the screen, where it moves nothing: a row
/// that moved down under the pointer would take the next click.
fn show_error(ctx: &egui::Context, rect: egui::Rect, width: f32, e: &str) {
    egui::Area::new(egui::Id::unique("picker-error"))
        .order(egui::Order::Foreground)
        .pivot(egui::Align2::CENTER_BOTTOM)
        .fixed_pos(egui::pos2(rect.center().x, rect.bottom() - 12.0))
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(Color32::from_gray(38))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(14, 8))
                .show(ui, |ui| {
                    ui.set_max_width(width);
                    ui.label(RichText::new(e).color(Color32::from_rgb(240, 120, 110)));
                });
        });
}

/// One recent slideshow: a double-click on it continues it, like its
/// Continue button.
fn recent_row(ui: &mut egui::Ui, i: usize, s: &Session, out: &mut Vec<Cmd>) {
    // The row's own sense lies under its buttons, which get their clicks.
    let row = ui.scope_builder(UiBuilder::new().sense(Sense::click()), |ui| {
        // A label would take the double-click.
        ui.style_mut().interaction.selectable_labels = false;
        let lit = ui.rect_contains_pointer(ui.response().rect);
        let frame = egui::Frame::new()
            .fill(if lit { Color32::from_white_alpha(8) } else { Color32::TRANSPARENT })
            .inner_margin(egui::Margin::symmetric(10, 8))
            .corner_radius(CornerRadius::same(6));
        frame.show(ui, |ui| {
            ui.set_width(ui.available_width());
            // The buttons first: the text gets the room that is left, and
            // is shortened to fit it.
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    // The second click of a double-click would remove the
                    // row that moves up under the pointer.
                    let x = icon_button(ui, Icon::Remove, "Remove from this list");
                    if x.clicked() && !x.double_clicked() {
                        out.push(Cmd::Forget(i));
                    }
                    let fresh = if s.sort == Sort::Random { "From the beginning, in a new random order" } else { "From the first slide" };
                    if s.last_path.is_some() && ui.button("Start over").on_hover_text(fresh).clicked() {
                        out.push(Cmd::Restart(i));
                    }
                    let label = if s.last_path.is_some() { "Continue" } else { "Start" };
                    if ui.add(egui::Button::new(RichText::new(label).strong()).min_size(vec2(84.0, 28.0))).clicked() {
                        out.push(Cmd::Resume(i));
                    }
                    ui.with_layout(Layout::top_down(Align::Min), |ui| row_text(ui, s));
                });
            });
        });
    });
    if row.response.double_clicked() {
        out.push(Cmd::Resume(i));
    }
}

/// A row's name, its order (which tells two sessions of one folder apart)
/// and where it stopped, and its path.
fn row_text(ui: &mut egui::Ui, s: &Session) {
    let icon = if s.kind == SourceKind::List { Icon::List } else { Icon::Folder };
    ui.horizontal(|ui| {
        let (at, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
        paint_icon(ui.painter(), icon, at.center(), Color32::from_gray(200));
        ui.add(egui::Label::new(RichText::new(s.name()).size(15.0).color(Color32::from_gray(230))).truncate());
    });
    let font = FontId::proportional(12.5);
    let mut summary = LayoutJob::default();
    summary.append(s.order(), 0.0, TextFormat::simple(font.clone(), Color32::from_gray(205)));
    summary.append(&format!(" • {}", s.details()), 0.0, TextFormat::simple(font, Color32::from_gray(150)));
    ui.add(egui::Label::new(summary).truncate());
    ui.add(egui::Label::new(RichText::new(s.source.display().to_string()).size(11.5).color(Color32::from_gray(100))).truncate());
}

#[cfg(test)]
mod tests {
    #[test]
    fn slide_time_reads_as_shown() {
        for text in ["5", "5 s", "5s", " 5 S "] {
            assert_eq!(super::parse_seconds(text), Some(5.0));
        }
        assert_eq!(super::parse_seconds("2,5"), Some(2.5));
        assert_eq!(super::parse_seconds("s"), None);
    }
}
