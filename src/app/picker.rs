//! The start screen: recent slideshows, and ways to open a new one.

use egui::text::{LayoutJob, TextFormat};
use egui::{Align, Color32, CornerRadius, FontId, Layout, RichText, Sense, UiBuilder, vec2};

use crate::collection::Sort;
use crate::store::{self, Session, Settings, SourceKind, State};
use crate::update::{self, Version};

use super::Cmd;
use super::chrome::{BAR_HEIGHT, Icon, WinState, double_clicked, icon_atom, icon_button, icon_button_enabled, paint_icon};
use super::phone;
use super::updates::{Ask, Status};

/// The height the help line at the foot of the start screen takes; where
/// that leaves too little for the Recent list, the line is left out.
const FOOTER: f32 = 44.0;
/// Where the start screen is at least this wide, news of an update stands
/// beside the title, and moves nothing when it comes; else it is below.
const NOTICE_BESIDE: f32 = 600.0;
/// The Recent list is at least this tall (two rows); in a window too short
/// for that, the whole start screen scrolls instead.
const MIN_LIST: f32 = 150.0;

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
    pub fn ui(&mut self, ui: &mut egui::Ui, state: &mut State, updates: &Status, out: &mut Vec<Cmd>, win: WinState) {
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, CornerRadius::ZERO, Color32::from_gray(18));
        // A title bar to move the window by (unless fullscreen), with the
        // window buttons.  Tab does not stop on it.
        let bar = egui::Rect::from_min_size(rect.min, vec2(rect.width(), BAR_HEIGHT));
        let bg = ui.interact(bar, egui::Id::unique("picker-drag"), Sense::CLICK | Sense::DRAG);
        if bg.drag_started() && !win.fullscreen {
            out.push(Cmd::DragWindow);
        }
        if double_clicked(&bg) {
            out.push(Cmd::Fullscreen);
        }
        ui.scope_builder(
            egui::UiBuilder::new().max_rect(bar.shrink2(vec2(10.0, 0.0))).layout(Layout::right_to_left(Align::Center)),
            |ui| {
                super::chrome::window_buttons(ui, out, win.fullscreen);
                ui.add_space(8.0);
                menu(ui, &mut state.settings, updates, out);
                // The phone plays what is in the Recent list.
                let tip = if state.recents.is_empty() { "Play on phone: open a folder first" } else { "Play on phone" };
                if icon_button_enabled(ui, Icon::Phone { on: win.phone }, tip, !state.recents.is_empty()) {
                    out.push(Cmd::Phone(phone::Ask::Show));
                }
            },
        );

        let width = rect.width().min(720.0) - 48.0;
        let body = egui::Rect::from_center_size(
            egui::pos2(rect.center().x, rect.top() + BAR_HEIGHT + (rect.height() - BAR_HEIGHT) / 2.0),
            vec2(width, rect.height() - BAR_HEIGHT - 32.0),
        );
        ui.scope_builder(egui::UiBuilder::new().max_rect(body).layout(Layout::top_down(Align::Min)), |ui| {
            // A window too short for all of it scrolls as a whole.
            let room = ui.available_height();
            let to_top = std::mem::take(&mut self.scroll_to_top);
            let mut screen = egui::ScrollArea::vertical().id_salt("start-screen").auto_shrink([false, false]);
            if to_top {
                screen = screen.vertical_scroll_offset(0.0);
            }
            screen.show(ui, |ui| {
                let top = ui.cursor().top();
                // The height left below what is laid out so far, less the
                // spacing that follows the next item.
                let below = |ui: &egui::Ui| room - (ui.cursor().top() - top) - ui.spacing().item_spacing.y;
                self.header(ui, state, updates, out);
                if state.recents.is_empty() {
                    ui.label(
                        RichText::new("Slideshows you open appear here, and continue where you left off.").color(Color32::from_gray(120)),
                    );
                } else {
                    ui.label(RichText::new("Recent").size(17.0).color(Color32::from_gray(220)));
                    ui.add_space(4.0);
                    let mut rows = |ui: &mut egui::Ui| {
                        for (i, s) in state.recents.iter().enumerate() {
                            // By what it is, not where: a row removed takes
                            // the focus with it, rather than passing it to the
                            // row that moves up into its place.
                            ui.push_id((&s.source, s.sort), |ui| recent_row(ui, i, s, out));
                        }
                    };
                    // A long list scrolls by itself, in what is left once the
                    // help line and the spacing after the list are set aside.
                    let list = below(ui) - ui.spacing().item_spacing.y - FOOTER;
                    if list >= MIN_LIST {
                        let mut area = egui::ScrollArea::vertical().auto_shrink([false, true]).max_height(list);
                        if to_top {
                            area = area.vertical_scroll_offset(0.0);
                        }
                        area.show(ui, rows);
                    } else {
                        rows(ui);
                    }
                }
                // The help line at the foot, where there is room for it.
                let left = below(ui);
                if left >= FOOTER {
                    ui.allocate_ui_with_layout(vec2(ui.available_width(), left), Layout::bottom_up(Align::Min), |ui| {
                        ui.label(
                            RichText::new(
                                "In a slideshow:   arrow keys step   Space pause   G jump   1 2 3 0 filter   Del delete   \
                                 F11 fullscreen   Esc returns here",
                            )
                            .size(12.0)
                            .color(Color32::from_gray(100)),
                        );
                    });
                }
            });
        });
        if let Some(e) = &self.error {
            show_error(ui.ctx(), rect, width, e);
        }
    }

    /// The title, the Open buttons and the settings for what they open.
    fn header(&mut self, ui: &mut egui::Ui, state: &mut State, updates: &Status, out: &mut Vec<Cmd>) {
        ui.add_space(8.0);
        let title = RichText::new("Instant Slideshow").size(26.0).color(Color32::from_gray(240));
        if ui.available_width() >= NOTICE_BESIDE {
            ui.horizontal(|ui| {
                ui.label(title);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| notice(ui, updates, true, out));
            });
        } else {
            ui.label(title);
            if *updates != Status::Nothing {
                ui.horizontal_wrapped(|ui| notice(ui, updates, false, out));
            }
        }
        ui.label(
            RichText::new("Open folders, a picture, or a list of files — or drop them on this window.").color(Color32::from_gray(150)),
        );
        ui.add_space(14.0);
        ui.horizontal_wrapped(|ui| {
            let button = |icon, label| egui::Button::new((icon_atom(icon), RichText::new(label).size(15.0))).min_size(vec2(150.0, 34.0));
            for (icon, label, tip, cmd) in [
                (Icon::Folder, "Open folders…", "One, or several to play together: select them with Ctrl or Shift", Cmd::PickFolders),
                (Icon::Picture, "Open file…", "A picture or video, to play its folder from there, or a list", Cmd::PickFile),
            ] {
                if reveal(ui.add(button(icon, label))).on_hover_text(tip).clicked() {
                    out.push(cmd);
                }
            }
        });
        ui.add_space(10.0);
        self.defaults(ui, state, out);
        ui.add_space(18.0);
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
            let sort = egui::ComboBox::from_id_salt("default-sort").selected_text(st.sort.label(false)).show_ui(ui, |ui| {
                for s in Sort::ALL {
                    ui.selectable_value(&mut st.sort, s, s.label(false));
                }
            });
            reveal(sort.response).on_hover_text(TIP);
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
            dragging = reveal(time).dragged();
            ui.label(RichText::new("per slide").color(Color32::from_gray(150)));
            ui.add_space(8.0);
            reveal(ui.checkbox(&mut st.recursive, "Include subfolders")).on_hover_text(TIP);
            if cfg!(windows) {
                reveal(ui.checkbox(&mut st.include_cloud_files, "Include online-only files"))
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

/// The menu in the title bar: which version this is, and its updates.
fn menu(ui: &mut egui::Ui, settings: &mut Settings, updates: &Status, out: &mut Vec<Cmd>) {
    let r = icon_button(ui, Icon::Menu, "Menu");
    egui::Popup::menu(&r).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
        let current = Version::current();
        ui.label(RichText::new(format!("Version {current}")).color(Color32::from_gray(150)));
        if ui.button("What's new in this version").clicked() {
            out.push(Cmd::Update(Ask::Page(current)));
            ui.close();
        }
        ui.separator();
        let busy = matches!(updates, Status::Asking | Status::Downloading(..) | Status::Installing(_) | Status::Ready(_));
        if ui.add_enabled(!busy, egui::Button::new("Check for updates now")).clicked() {
            out.push(Cmd::Update(Ask::Look));
            ui.close();
        }
        let before = settings.clone();
        let tip = "Asks GitHub for the number of the newest version. Nothing about you or your files is sent, and nothing is \
                   installed unless you say so.";
        if ui.checkbox(&mut settings.check_for_updates, "Check for updates once a day").on_hover_text(tip).changed() {
            out.push(Cmd::SaveSettings(before));
        }
    });
}

/// News of an update, with its buttons.  `beside` the title it is laid out
/// from the right.
fn notice(ui: &mut egui::Ui, updates: &Status, beside: bool, out: &mut Vec<Cmd>) {
    let current = Version::current();
    let page = |label, version| (label, Ask::Page(version));
    let (text, buttons) = match *updates {
        Status::Nothing => return,
        Status::Asking => ("Checking for updates…".into(), vec![]),
        Status::Newest => (format!("Version {current} is the newest"), vec![]),
        Status::Out { version, .. } if !update::packaged() => {
            (format!("Version {version} is available"), vec![page("Download page", version)])
        }
        Status::Out { version, failed: false } => {
            (format!("Version {version} is available"), vec![("Update", Ask::Install), page("What's new", version)])
        }
        Status::Out { version, failed: true } => {
            (format!("Version {version} is available"), vec![("Try again", Ask::Install), page("Download page", version)])
        }
        Status::Downloading(version, percent) => (format!("Downloading version {version}… {percent}%"), vec![("Cancel", Ask::Cancel)]),
        Status::Installing(version) => (format!("Installing version {version}…"), vec![]),
        Status::Ready(version) => (format!("Version {version} is installed"), vec![("Restart now", Ask::Restart)]),
        Status::Updated => (format!("Updated to version {current}"), vec![page("What's new", current)]),
    };
    let text = RichText::new(text).color(Color32::from_gray(200));
    let mut button = |ui: &mut egui::Ui, (label, ask): (&str, Ask)| {
        if reveal(ui.button(label)).clicked() {
            out.push(Cmd::Update(ask));
        }
    };
    if beside {
        buttons.into_iter().rev().for_each(|b| button(ui, b));
        ui.label(text);
    } else {
        ui.label(text);
        buttons.into_iter().for_each(|b| button(ui, b));
    }
}

/// Scroll a widget into view when Tab moves to it: egui does not.
pub(super) fn reveal(r: egui::Response) -> egui::Response {
    if r.gained_focus() {
        r.scroll_to_me(None);
    }
    r
}

/// Seconds as typed into the slide time: "5", "5 s", "5s" or "2,5".
fn parse_seconds(text: &str) -> Option<f64> {
    text.trim().trim_end_matches(['s', 'S']).trim().replace(',', ".").parse().ok()
}

/// A message over the foot of the screen, where it moves nothing: a row
/// that moved down under the pointer would take the next click.
fn show_error(ctx: &egui::Context, rect: egui::Rect, width: f32, e: &str) {
    egui::Area::new(egui::Id::unique("picker-error"))
        .order(egui::Order::Middle)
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
    // Tab passes it by, for its buttons.
    let row = ui.scope_builder(UiBuilder::new().sense(Sense::CLICK), |ui| {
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
                    // The rest of a double or triple click would remove the
                    // row that moves up under the pointer: it goes nowhere
                    // (see `Click::away`), and egui's count says so too.
                    let x = reveal(icon_button(ui, Icon::Remove, "Remove from this list"));
                    if x.clicked() && !x.double_clicked() {
                        out.push(Cmd::Forget(i));
                    }
                    let fresh = if s.sort == Sort::Random { "From the beginning, in a new random order" } else { "From the first slide" };
                    if s.last_path.is_some() && reveal(ui.button("Start over")).on_hover_text(fresh).clicked() {
                        out.push(Cmd::Restart(i));
                    }
                    let label = if s.last_path.is_some() { "Continue" } else { "Start" };
                    if reveal(ui.add(egui::Button::new(RichText::new(label).strong()).min_size(vec2(84.0, 28.0)))).clicked() {
                        out.push(Cmd::Resume(i));
                    }
                    ui.with_layout(Layout::top_down(Align::Min), |ui| row_text(ui, s));
                });
            });
        });
    });
    if double_clicked(&row.response) {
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
    ui.add(egui::Label::new(RichText::new(s.source.listed(", ")).size(11.5).color(Color32::from_gray(100))).truncate());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Whether the start screen in a window of `size`, with `n` recent
    /// slideshows, shows all of the help line.
    fn help_shown(size: egui::Vec2, n: usize) -> bool {
        let mut state = State::default();
        for i in 0..n {
            state.recents.push(Session::new(PathBuf::from(format!("/photos/{i}")), SourceKind::Folder, Sort::Name, 5.0, true));
        }
        let (ctx, mut picker) = (egui::Context::default(), Picker::default());
        let mut shapes = Vec::new();
        for _ in 0..3 {
            let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)), ..Default::default() };
            shapes = ctx.run_ui(input, |ui| picker.ui(ui, &mut state, &Status::Nothing, &mut Vec::new(), WinState::default())).shapes;
        }
        shapes.iter().any(|c| match &c.shape {
            egui::Shape::Text(t) => t.galley.text().contains("Esc returns here") && c.clip_rect.contains_rect(t.visual_bounding_rect()),
            _ => false,
        })
    }

    #[test]
    fn the_help_line_shows_however_long_the_recent_list() {
        for n in [0, 2, 5, 30] {
            for h in [560.0, 680.0, 800.0, 1000.0] {
                assert!(help_shown(egui::vec2(1088.0, h), n), "{n} recents, {h} high");
            }
        }
        // Too short for it and two rows of the list, it is left out.
        assert!(!help_shown(egui::vec2(1088.0, 360.0), 5));
    }

    /// The start screen's texts, as laid out in a window of `size`.
    fn texts(size: egui::Vec2, updates: &Status) -> Vec<(String, egui::Rect)> {
        let (ctx, mut picker, mut state) = (egui::Context::default(), Picker::default(), State::default());
        let mut shapes = Vec::new();
        for _ in 0..3 {
            let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)), ..Default::default() };
            shapes = ctx.run_ui(input, |ui| picker.ui(ui, &mut state, updates, &mut Vec::new(), WinState::default())).shapes;
        }
        let text = |c: egui::epaint::ClippedShape| match c.shape {
            egui::Shape::Text(t) => Some((t.galley.text().to_owned(), t.visual_bounding_rect())),
            _ => None,
        };
        shapes.into_iter().filter_map(text).collect()
    }

    #[test]
    fn news_of_an_update_fits_beside_the_title_and_moves_nothing() {
        let version = Version::parse("12.10.10").unwrap();
        let all = [
            Status::Asking,
            Status::Newest,
            Status::Out { version, failed: false },
            Status::Out { version, failed: true },
            Status::Downloading(version, 100),
            Status::Installing(version),
            Status::Ready(version),
            Status::Updated,
        ];
        for width in [660.0, 1280.0] {
            let size = egui::vec2(width, 700.0);
            let quiet = texts(size, &Status::Nothing);
            let title = quiet.iter().find(|(t, _)| t == "Instant Slideshow").unwrap().1;
            for status in &all {
                let shown = texts(size, status);
                let (same, news): (Vec<_>, Vec<_>) = shown.into_iter().partition(|t| quiet.contains(t));
                assert_eq!(same, quiet, "{status:?} at {width}");
                assert!(!news.is_empty());
                for (text, at) in news {
                    assert!(at.left() > title.right() && at.right() < width && title.y_range().contains(at.center().y), "{text} at {at:?}");
                }
            }
        }
    }

    #[test]
    fn a_double_click_on_the_title_bar_needs_both_clicks_on_it() {
        let (ctx, mut picker, mut state) = (egui::Context::default(), Picker::default(), State::default());
        let size = egui::vec2(1280.0, 800.0);
        // Where the slideshow's Home button is, on the start screen's bar.
        let at = egui::pos2(26.0, 19.0);
        let mut frame = |time: f64, pressed: Option<bool>, picker_shown: bool| {
            let mut events = vec![egui::Event::PointerMoved(at)];
            if let Some(pressed) = pressed {
                let modifiers = egui::Modifiers::NONE;
                events.push(egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers });
            }
            let screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size));
            let input = egui::RawInput { screen_rect, time: Some(time), events, ..Default::default() };
            let mut out = Vec::new();
            let _ = ctx.run_ui(input, |ui| {
                if picker_shown {
                    picker.ui(ui, &mut state, &Status::Nothing, &mut out, WinState::default());
                } else {
                    ui.put(egui::Rect::from_center_size(at, egui::vec2(32.0, 28.0)), egui::Button::new("Home"));
                }
            });
            out.iter().filter(|c| matches!(c, Cmd::Fullscreen)).count()
        };
        // A click on Home opens the start screen, under a second click.
        let clicks = [(0.0, None, false), (0.02, Some(true), false), (0.08, Some(false), false), (0.1, None, true)];
        let second = [(0.15, Some(true), true), (0.2, Some(false), true), (0.25, None, true)];
        assert_eq!(clicks.into_iter().chain(second).map(|(t, p, s)| frame(t, p, s)).sum::<usize>(), 0);
        // Two clicks on the bar itself.
        let double = [(1.0, Some(true)), (1.05, Some(false)), (1.15, Some(true)), (1.2, Some(false)), (1.25, None)];
        assert_eq!(double.into_iter().map(|(t, p)| frame(t, p, true)).sum::<usize>(), 1);
    }

    #[test]
    fn slide_time_reads_as_shown() {
        for text in ["5", "5 s", "5s", " 5 S "] {
            assert_eq!(super::parse_seconds(text), Some(5.0));
        }
        assert_eq!(super::parse_seconds("2,5"), Some(2.5));
        assert_eq!(super::parse_seconds("s"), None);
    }
}
