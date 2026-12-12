//! The start screen: recent slideshows, and ways to open a new one.

use egui::{Align, Color32, CornerRadius, Layout, RichText, Sense, vec2};

use crate::collection::Sort;
use crate::store::{self, Session, Settings, SourceKind, State};

use super::Cmd;
use super::chrome::BAR_HEIGHT;

#[derive(Default)]
pub struct Picker {
    pub error: Option<String>,
    /// The settings as last saved, while a change waits to be saved (the
    /// slide time, until its drag ends).
    unsaved: Option<Settings>,
}

impl Picker {
    pub fn ui(&mut self, ui: &mut egui::Ui, state: &mut State, out: &mut Vec<Cmd>, fullscreen: bool) {
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, CornerRadius::ZERO, Color32::from_gray(18));
        // A title bar to move the window by, with the window buttons.
        let bar = egui::Rect::from_min_size(rect.min, vec2(rect.width(), BAR_HEIGHT));
        let bg = ui.interact(bar, egui::Id::unique("picker-drag"), Sense::click_and_drag());
        if bg.drag_started() {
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
                if ui.add(egui::Button::new(RichText::new("📁  Open folder…").size(15.0)).min_size(vec2(150.0, 34.0))).clicked() {
                    out.push(Cmd::PickFolder);
                }
                if ui.add(egui::Button::new(RichText::new("🖼  Open file…").size(15.0)).min_size(vec2(150.0, 34.0))).clicked() {
                    out.push(Cmd::PickFile);
                }
            });
            ui.add_space(10.0);
            self.defaults(ui, state, out);
            if let Some(e) = &self.error {
                ui.add_space(8.0);
                ui.label(RichText::new(e).color(Color32::from_rgb(240, 120, 110)));
            }
            ui.add_space(18.0);
            if state.recents.is_empty() {
                ui.label(RichText::new("Slideshows you open appear here, and continue where you left off.").color(Color32::from_gray(120)));
            } else {
                ui.label(RichText::new("Recent").size(17.0).color(Color32::from_gray(220)));
                ui.add_space(4.0);
                egui::ScrollArea::vertical().auto_shrink([false, true]).max_height(ui.available_height() - 28.0).show(ui, |ui| {
                    for (i, s) in state.recents.iter().enumerate() {
                        recent_row(ui, i, s, out);
                    }
                });
            }
            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                ui.label(
                    RichText::new("← → navigate   Space pause   F11 fullscreen   Del delete   G jump   1 2 3 0 filter")
                        .size(12.0)
                        .color(Color32::from_gray(100)),
                );
            });
        });
    }

    /// Settings new slideshows start with.
    fn defaults(&mut self, ui: &mut egui::Ui, state: &mut State, out: &mut Vec<Cmd>) {
        let st = &mut state.settings;
        let before = st.clone();
        let mut dragging = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("New slideshows:").color(Color32::from_gray(150)));
            egui::ComboBox::from_id_salt("default-sort").selected_text(st.sort.label(false)).show_ui(ui, |ui| {
                for s in Sort::ALL {
                    ui.selectable_value(&mut st.sort, s, s.label(false));
                }
            });
            let time = ui
                .add(
                    egui::DragValue::new(&mut st.duration)
                        .range(store::MIN_DURATION..=store::MAX_DURATION)
                        .speed(0.2)
                        .custom_formatter(|v, _| format!("{} s", store::trim_float(v))),
                )
                .on_hover_text("Seconds per slide");
            dragging = time.dragged();
            ui.checkbox(&mut st.recursive, "Include subfolders");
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

fn recent_row(ui: &mut egui::Ui, i: usize, s: &Session, out: &mut Vec<Cmd>) {
    let frame = egui::Frame::new().inner_margin(egui::Margin::symmetric(10, 8)).corner_radius(CornerRadius::same(6));
    let resp = frame
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            // The buttons first: the text gets the room that is left, and
            // is shortened to fit it.
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(egui::Button::new("✕").frame(false)).on_hover_text("Remove from this list").clicked() {
                        out.push(Cmd::Forget(i));
                    }
                    if s.last_path.is_some() && ui.button("Start over").on_hover_text("From the beginning, in a new random order").clicked()
                    {
                        out.push(Cmd::Restart(i));
                    }
                    let label = if s.last_path.is_some() { "Continue" } else { "Start" };
                    if ui.add(egui::Button::new(RichText::new(label).strong()).min_size(vec2(84.0, 28.0))).clicked() {
                        out.push(Cmd::Resume(i));
                    }
                    ui.with_layout(Layout::top_down(Align::Min), |ui| {
                        let icon = if s.kind == SourceKind::List { "📄" } else { "📁" };
                        ui.add(
                            egui::Label::new(RichText::new(format!("{icon}  {}", s.name())).size(15.0).color(Color32::from_gray(230)))
                                .truncate(),
                        );
                        ui.add(egui::Label::new(RichText::new(s.summary()).size(12.5).color(Color32::from_gray(150))).truncate());
                        ui.add(
                            egui::Label::new(RichText::new(s.source.display().to_string()).size(11.5).color(Color32::from_gray(100)))
                                .truncate(),
                        );
                    });
                });
            });
        })
        .response;
    let hovered = ui.rect_contains_pointer(resp.rect);
    if hovered {
        ui.painter().rect_filled(resp.rect, CornerRadius::same(6), Color32::from_white_alpha(8));
    }
    if resp.interact(Sense::click()).double_clicked() {
        out.push(Cmd::Resume(i));
    }
}
