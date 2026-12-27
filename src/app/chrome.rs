//! Drawing the viewer: the slide itself, and the chrome that fades in over
//! it while the mouse moves.

use std::sync::Arc;
use std::time::Instant;

use egui::text::LayoutJob;
use egui::{
    Align, Color32, CornerRadius, FontId, Galley, Id, Layout, Mesh, Order, Pos2, Rect, RichText, Sense, Stroke, UiBuilder, Vec2, pos2, vec2,
};

use crate::collection::Sort;
use crate::media::format::{Category, filter_label};
use crate::store::{self, SourceKind};

use super::Cmd;
use super::folders;
use super::phone::Ask;
use super::slides::{Img, Slide};
use super::texture::Texture;
use super::viewer::{Action, Viewer};

pub const BAR_HEIGHT: f32 = 38.0;
const VIDEO_BAR_HEIGHT: f32 = 44.0;
const SCRUBBER_HEIGHT: f32 = 64.0;
pub const ACCENT: Color32 = Color32::from_rgb(90, 160, 255);
/// A top bar narrower than this leaves the order and filter to the menu.
const COMPACT_BAR: f32 = 800.0;
/// Below this width (points) the top bar has no Previous, Next, Open, Phone,
/// Delete and Undo buttons: the keys do them all, and the menu the last four.
const BUTTONS_BAR: f32 = 556.0;
/// Room kept between a message and the window's sides and foot.
const MESSAGE_MARGIN: f32 = 12.0;

/// Window state the chrome reflects.
#[derive(Clone, Copy, Default)]
pub struct WinState {
    pub fullscreen: bool,
    /// The phone view is on.
    pub phone: bool,
}

impl Viewer {
    pub fn ui(&mut self, ui: &mut egui::Ui, out: &mut Vec<Cmd>, win: WinState) {
        let now = Instant::now();
        let rect = ui.max_rect();
        let ctx = ui.ctx().clone();
        self.dirty = false;
        if self.draw_media(ui, rect, now) {
            self.blank_since = None;
        } else {
            // Only a picture that is on screen may be held for the next.
            self.last_drawn = None;
            // Still loading: once "Loading…" shows, the next slides of a
            // held arrow key show it at once too.
            if self.draw_message(ui, rect, now) {
                self.blank_since.get_or_insert(now);
            } else {
                self.blank_since = None;
            }
        }
        let alpha = self.chrome_alpha(now);
        if alpha > 0.0 {
            self.top_bar(&ctx, rect, alpha, out, win);
            if self.current_video().is_some() {
                self.video_bar(&ctx, rect, alpha, out);
            } else {
                self.progress_line(ui, rect, alpha, now);
            }
        } else if self.paused {
            // Drawn, not a glyph: fonts without one show a box.
            let at = rect.right_top() + vec2(-24.0, 12.0);
            for x in [0.0, 6.0] {
                let bar = Rect::from_min_size(at + vec2(x, 0.0), vec2(4.0, 14.0));
                ui.painter().rect_filled(bar, CornerRadius::same(1), Color32::from_white_alpha(90));
            }
        }
        if self.scrubber {
            self.scrubber_panel(&ctx, rect, out);
        }
        self.draw_toast(&ctx, rect);
        // The controls stay while the pointer is on them or a menu is open.
        if ctx.is_pointer_over_egui() || ctx.egui_is_using_pointer() || egui::Popup::is_any_open(&ctx) {
            self.activity = now;
        }
        // No control keeps the keyboard: the viewer's keys always work, and
        // Space or Enter never press a button that Tab or an arrow key
        // focused.  Those of a panel over the slideshow do.
        ctx.memory_mut(|m| {
            if m.top_modal_layer().is_none()
                && let Some(id) = m.focused()
            {
                m.surrender_focus(id);
            }
        });
    }

    /// The texture to show for `slide` and the size to lay it out at.
    fn visual(&self, slide: Slide) -> Option<(egui::TextureId, (u32, u32))> {
        let id = slide.id;
        if let Some(Ok(v)) = &self.video
            && let Some(t) = v.picture(id)
        {
            return Some(t);
        }
        if let Some(p) = self.players.get(&id)
            && let Some(Img::Gpu(t)) = p.frame()
        {
            return Some((t.id, t.size));
        }
        if let Some(e) = self.cache.peek(slide)
            && let Some(t) = e.img.texture()
        {
            return Some((t.id, e.full_size));
        }
        self.cache.thumbs.get(&id).and_then(Img::texture).map(|t: &Texture| (t.id, t.size))
    }

    /// What stays on screen of `slide` while the next one opens: its
    /// picture or, for a video, its last frame.
    fn held(&self, slide: Slide) -> Option<(egui::TextureId, (u32, u32))> {
        if let Some(Ok(v)) = &self.video
            && let Some(t) = v.held(slide.id)
        {
            return Some(t);
        }
        self.visual(slide)
    }

    /// Draw the current slide (or, briefly, the previous one).  Returns
    /// false when there is nothing to draw.
    fn draw_media(&mut self, ui: &mut egui::Ui, rect: Rect, now: Instant) -> bool {
        let Some(cur) = self.slide() else { return false };
        let (is_cur, (tex_id, size), view) = if let Some(v) = self.visual(cur) {
            (true, v, self.view)
        } else if !self.has_picture(cur)
            && now < self.nav_at + self.hold()
            && let Some(v) = self.last_drawn.and_then(|l| self.held(l))
        {
            (false, v, Default::default())
        } else {
            return false;
        };
        let turns = view.turns;
        if is_cur {
            self.last_drawn = Some(cur);
            self.cache.touch(cur);
        }
        let (w, h) = if turns % 2 == 1 { (size.1 as f32, size.0 as f32) } else { (size.0 as f32, size.1 as f32) };
        let zoom = if view.zoom > 0.0 { view.zoom } else { 1.0 };
        let scale = (rect.width() / w).min(rect.height() / h) * zoom;
        let shown = vec2(w * scale, h * scale);
        // Keep the picture on screen: it may not be panned past its edges.
        let limit = ((shown - rect.size()) * 0.5).max(Vec2::ZERO);
        let pan = view.pan.clamp(-limit, limit);
        if is_cur {
            self.view.pan = pan;
            self.stage_center = Some(rect.center());
        }
        let ppp = ui.ctx().pixels_per_point();
        let center = rect.center() + pan;
        // Whole device pixels, so an image shown 1:1 stays sharp.
        let min = ((center - shown * 0.5) * ppp).round() / ppp;
        let r = Rect::from_min_size(min, shown);
        let corners = [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom()];
        let uvs = [pos2(0.0, 0.0), pos2(1.0, 0.0), pos2(1.0, 1.0), pos2(0.0, 1.0)];
        let mut mesh = Mesh::with_texture(tex_id);
        for (i, c) in corners.iter().enumerate() {
            mesh.vertices.push(egui::epaint::Vertex { pos: *c, uv: uvs[(i + 4 - turns as usize) % 4], color: Color32::WHITE });
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        ui.painter().add(mesh);
        true
    }

    /// Text in place of a picture: loading, failed, empty, no video support.
    /// The screen is left blank for a moment rather than flash "Loading…"
    /// before a quick decode.  Returns whether the slide is still loading.
    fn draw_message(&self, ui: &egui::Ui, rect: Rect, now: Instant) -> bool {
        let coll = &self.src.coll;
        let mut loading = false;
        let (title, detail) = match self.slide() {
            Some(slide) => {
                let id = slide.id;
                let name = coll.name(id).to_owned();
                if let Some(e) = self.cache.failed.get(&slide).or_else(|| self.players.get(&id).and_then(|p| p.error.as_ref())) {
                    (format!("Cannot show {name}"), e.clone())
                } else if let Some(e) = coll.format(id).is_video().then(|| self.video_error()).flatten() {
                    (format!("Cannot play {name}"), e.to_owned())
                } else if self.current_video().is_some_and(|v| v.no_video) {
                    (name, "Sound only".to_owned())
                } else if now >= self.blank_until() {
                    loading = true;
                    (name, "Loading…".to_owned())
                } else {
                    return true;
                }
            }
            None if coll.done && coll.count(self.nav.mask) == 0 && !coll.is_empty() => {
                (format!("No {} here", filter_label(self.nav.mask).to_lowercase()), "Press 0 to show everything".to_owned())
            }
            None if coll.done => {
                ("No images or videos found".to_owned(), coll.stats.why_empty().unwrap_or_else(|| self.session.source.listed("\n")))
            }
            None => ("Looking for pictures…".to_owned(), self.session.source.listed("\n")),
        };
        let p = ui.painter();
        for (at, galley) in message_layout(p, rect, title, detail) {
            p.galley(at, galley, Color32::PLACEHOLDER);
        }
        loading
    }

    fn top_bar(&mut self, ctx: &egui::Context, rect: Rect, alpha: f32, out: &mut Vec<Cmd>, win: WinState) {
        let bar = Rect::from_min_size(rect.min, vec2(rect.width(), BAR_HEIGHT));
        strip(ctx, Id::unique("top-bar"), bar, |ui| {
            ui.set_opacity(alpha);
            ui.painter().rect_filled(bar, CornerRadius::ZERO, Color32::from_black_alpha(170));
            // How far through the slideshow, at a glance, beside the counter.
            if let Some(f) = self.through() {
                let y = bar.bottom() - 1.0;
                let line = [pos2(bar.left(), y), pos2(bar.left() + bar.width() * f, y)];
                ui.painter().line_segment(line, Stroke::new(2.0, ACCENT.gamma_multiply(0.9)));
            }
            // The bar's empty space moves the window, like a title bar, but
            // not a fullscreen one: Windows would slide it off its monitor.
            // It is no place for Tab to stop.
            let bg = ui.interact(bar, Id::unique("top-bar-drag"), Sense::CLICK | Sense::DRAG);
            if bg.drag_started() && !win.fullscreen {
                out.push(Cmd::DragWindow);
            }
            if double_clicked(&bg) {
                out.push(Cmd::Fullscreen);
            }
            let inner = bar.shrink2(vec2(10.0, 0.0));
            // In a narrow window the order and filter move into the menu.
            let compact = inner.width() < COMPACT_BAR;
            ui.scope_builder(UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center)), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if icon_button(ui, Icon::Home, "Start screen (Esc)").clicked() {
                    out.push(Cmd::Picker);
                }
                ui.add_space(8.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    window_buttons(ui, out, win.fullscreen);
                    ui.add_space(8.0);
                    self.menu(ui, out, compact);
                    if !compact {
                        egui::ComboBox::from_id_salt("filter")
                            .width(110.0)
                            .selected_text(filter_label(self.nav.mask))
                            .show_ui(ui, |ui| self.filter_choices(ui, out))
                            .response
                            .on_hover_text("What to show");
                        egui::ComboBox::from_id_salt("order")
                            .width(110.0)
                            .selected_text(self.session.order())
                            .show_ui(ui, |ui| self.order_choices(ui, out))
                            .response
                            .on_hover_text("Order: a change keeps the picture on screen");
                    }
                    self.duration_control(ui, out);
                    // Buttons for what the keys do, where there is room.
                    let buttons = inner.width() >= BUTTONS_BAR;
                    let mut act = |ui: &mut egui::Ui, icon, tip, enabled, cmd| {
                        if icon_button_enabled(ui, icon, tip, enabled) {
                            out.push(cmd);
                        }
                    };
                    if buttons {
                        ui.add_space(6.0);
                        // Always in its place, lit only with something to
                        // undo, so a quick second click on Delete never lands
                        // on it.
                        if super::ops::CAN_RESTORE {
                            act(ui, Icon::Undo, "Undo delete (Ctrl+Z)", !self.undo.is_empty(), Cmd::View(Action::Undo));
                        }
                        let tip = if cfg!(windows) { "Move to the Recycle Bin (Del)" } else { "Move to the Trash (Del)" };
                        act(ui, Icon::Delete, tip, self.nav.current.is_some(), Cmd::View(Action::Delete));
                        ui.add_space(6.0);
                        act(ui, Icon::Phone { on: win.phone }, "Play on phone (P)", true, Cmd::Phone(Ask::Show));
                        act(ui, Icon::Open, "Open in the default app (O)", self.nav.current.is_some(), Cmd::View(Action::OpenDefault));
                        ui.add_space(6.0);
                        act(ui, Icon::Next, "Next (Right arrow)", true, Cmd::View(Action::Next));
                    }
                    let (play, tip) = if self.paused { (Icon::Play, "Play (Space)") } else { (Icon::Pause, "Pause (Space)") };
                    act(ui, play, tip, true, Cmd::View(Action::TogglePause));
                    if buttons {
                        act(ui, Icon::Prev, "Previous (Left arrow)", true, Cmd::View(Action::Prev));
                    }
                    ui.add_space(12.0);
                    self.title(ui);
                });
            });
        });
    }

    /// What is shown, and where in the collection, with the folder it is in
    /// below.  In a narrow window the name is shortened first, then left out
    /// with its folder, and then the counter.
    fn title(&self, ui: &mut egui::Ui) {
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing = vec2(10.0, 0.0);
            // The bar under the text moves the window, and Ctrl+C is for the
            // picture.
            ui.style_mut().interaction.selectable_labels = false;
            let galley = |ui: &egui::Ui, text: RichText, wrap, room| {
                egui::WidgetText::from(text).into_galley(ui, Some(wrap), room, egui::TextStyle::Body)
            };
            // Light enough to read over a white picture.
            let grey = Color32::from_gray(170);
            let counter = RichText::new(self.counter()).color(grey).size(13.0);
            let counter = galley(ui, counter, egui::TextWrapMode::Extend, f32::INFINITY);
            let width = ui.available_width();
            let room = width - counter.size().x - ui.spacing().item_spacing.x;
            let Some(id) = self.nav.current.filter(|_| room > 40.0) else {
                if counter.size().x <= width {
                    ui.label(counter);
                }
                return;
            };
            let path = self.src.coll.path(id);
            let name = RichText::new(self.src.coll.name(id)).color(Color32::from_gray(235)).size(14.0);
            let name = galley(ui, name, egui::TextWrapMode::Truncate, room);
            let folder = |text: String| RichText::new(text).color(grey).size(11.5);
            let fits = |text: &str| galley(ui, folder(text.into()), egui::TextWrapMode::Extend, f32::INFINITY).size().x <= width;
            let folder = galley(ui, folder(shorten_way(&self.session.source.way_to(&path), fits)), egui::TextWrapMode::Truncate, width);
            let height = name.size().y + folder.size().y;
            let at = pos2(ui.cursor().left(), ui.max_rect().center().y - height * 0.5);
            let lines = Rect::from_min_size(at, vec2(width, height));
            ui.scope_builder(UiBuilder::new().max_rect(lines).layout(Layout::top_down(Align::Min)), |ui| {
                // As high as the text: a row is as high as a button otherwise.
                ui.spacing_mut().interact_size.y = 0.0;
                let full = path.display().to_string();
                ui.horizontal(|ui| {
                    ui.label(name).on_hover_text(&full);
                    ui.label(counter);
                });
                ui.label(folder).on_hover_text(&full);
            });
        });
    }

    /// The filters, with their keys.
    fn filter_choices(&self, ui: &mut egui::Ui, out: &mut Vec<Cmd>) {
        for (mask, key) in [(7u8, "0"), (1, "1"), (2, "2"), (4, "3")] {
            let label = format!("{}   {key}", filter_label(mask));
            if ui.selectable_label(self.nav.mask == mask, label).clicked() {
                out.push(Cmd::View(Action::Filter(mask)));
                ui.close();
            }
        }
    }

    /// The orders.  Another one plays the slideshow in it from the picture
    /// on screen.
    fn order_choices(&self, ui: &mut egui::Ui, out: &mut Vec<Cmd>) {
        let list = self.session.kind == SourceKind::List;
        for sort in Sort::ALL {
            if ui.selectable_label(self.session.sort == sort, sort.label(list)).clicked() {
                if sort != self.session.sort {
                    out.push(Cmd::Reorder(sort));
                }
                ui.close();
            }
        }
    }

    /// Seconds per slide: click for a choice, scroll for a step at a time.
    fn duration_control(&mut self, ui: &mut egui::Ui, out: &mut Vec<Cmd>) {
        let button = egui::Button::new(format!("{} s", store::trim_float(self.session.duration))).frame(false).min_size(vec2(44.0, 28.0));
        let r = ui.add(button).on_hover_text("Seconds per slide: click to choose, scroll here, or [ and ]");
        if r.hovered() {
            // A wheel notch is a step; a touchpad's smaller amounts add up.
            self.duration_wheel += ui.input(|i| {
                let scroll = |e: &egui::Event| match e {
                    egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta, .. } => delta.y / 50.0,
                    egui::Event::MouseWheel { delta, .. } => delta.y,
                    _ => 0.0,
                };
                i.raw.events.iter().map(scroll).sum::<f32>()
            });
            let steps = self.duration_wheel.trunc();
            if steps != 0.0 {
                self.duration_wheel -= steps;
                out.push(Cmd::View(Action::Duration(steps as i32)));
            }
        } else {
            self.duration_wheel = 0.0;
        }
        egui::Popup::menu(&r).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
            ui.set_min_width(150.0);
            ui.horizontal_wrapped(|ui| {
                for s in [1.0, 2.0, 3.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0] {
                    let label = format!("{} s", store::trim_float(s));
                    if ui.selectable_label(self.session.duration == s, label).clicked() {
                        out.push(Cmd::View(Action::SetDuration(s)));
                        ui.close();
                    }
                }
            });
        });
    }

    /// The ☰ menu; `compact` adds the order and filter, which a narrow
    /// top bar leaves out.
    fn menu(&self, ui: &mut egui::Ui, out: &mut Vec<Cmd>, compact: bool) {
        let r = icon_button(ui, Icon::Menu, "Menu");
        egui::Popup::menu(&r).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
            // In a short window it scrolls rather than running off the foot.
            let room = (ui.ctx().content_rect().height() - BAR_HEIGHT - 16.0).max(80.0);
            egui::ScrollArea::vertical().max_height(room).show(ui, |ui| self.menu_items(ui, out, compact));
        });
    }

    fn menu_items(&self, ui: &mut egui::Ui, out: &mut Vec<Cmd>, compact: bool) {
        menu_item(ui, out, "Start screen", "Esc", Cmd::Picker);
        menu_item(ui, out, "Jump to…", "G", Cmd::View(Action::ToggleScrubber));
        if self.page().is_some() {
            menu_item(ui, out, "Next file", "Shift+Right", Cmd::View(Action::File(true)));
            menu_item(ui, out, "Previous file", "Shift+Left", Cmd::View(Action::File(false)));
        }
        ui.separator();
        if compact {
            ui.menu_button("Order", |ui| self.order_choices(ui, out));
            ui.menu_button("Show", |ui| self.filter_choices(ui, out));
        }
        if self.session.kind == SourceKind::Folder {
            menu_item(ui, out, "Folders…", "", Cmd::Folders(folders::Ask::Show));
        }
        ui.separator();
        menu_item(ui, out, "Copy picture", "Ctrl+C", Cmd::View(Action::Copy));
        menu_item(ui, out, "Open in the default app", "O", Cmd::View(Action::OpenDefault));
        menu_item(ui, out, "Show in folder", "", Cmd::View(Action::Reveal));
        menu_item(ui, out, "Play on phone…", "P", Cmd::Phone(Ask::Show));
        menu_item(ui, out, "Rotate", "R", Cmd::View(Action::Rotate(1)));
        ui.separator();
        menu_item(ui, out, "Delete", "Del", Cmd::View(Action::Delete));
        menu_item(ui, out, "Undo delete", "Ctrl+Z", Cmd::View(Action::Undo));
    }

    /// How far through the slideshow the slide on screen is (0 to 1), once
    /// the scan has found them all.
    fn through(&self) -> Option<f32> {
        let coll = &self.src.coll;
        if !coll.done {
            return None;
        }
        let n = coll.count(self.nav.mask);
        let p = self.position().filter(|&p| p < n)?;
        Some((p + 1) as f32 / n as f32)
    }

    /// "1,234 / 56,789", with a note while the scan still runs and how many
    /// things could not be read.  Just the count for a slide with no place
    /// among them yet: one the filter does not show, or a saved place the
    /// scan has not counted up to.
    pub fn counter(&self) -> String {
        let coll = &self.src.coll;
        let n = coll.count(self.nav.mask);
        let mut s = match self.position().filter(|&p| p < n) {
            Some(p) => format!("{} / {}", store::group(p + 1), store::group(n)),
            None => store::group(n),
        };
        if let Some((page, pages)) = self.page() {
            s.push_str(&format!("   page {} of {}", store::group(page as usize), store::group(pages as usize)));
        }
        if !coll.done {
            s.push_str(" …");
        }
        for note in coll.stats.notes() {
            s.push_str(&format!("   {note}"));
        }
        // Failures carried over from before a rebuild count once the scan
        // finds their files in this slideshow (see `Viewer::adopt`).
        match self.failed_files.keys().filter(|&&id| coll.is_indexed(id) || Some(id) == self.nav.current).count() {
            0 => {}
            1 => s.push_str("   1 file failed"),
            n => s.push_str(&format!("   {} files failed", store::group(n))),
        }
        s
    }

    fn progress_line(&self, ui: &egui::Ui, rect: Rect, alpha: f32, now: Instant) {
        let Some(id) = self.nav.current else { return };
        let Some(at) = self.shown_at else { return };
        if self.category(id) == Category::Video {
            return;
        }
        let elapsed = if self.paused { self.paused_elapsed() } else { now.duration_since(at) };
        let f = (elapsed.as_secs_f32() / self.duration().as_secs_f32().max(0.1)).min(1.0);
        let y = rect.bottom() - 1.5;
        let color = ACCENT.gamma_multiply(alpha * 0.8);
        ui.painter().line_segment([pos2(rect.left(), y), pos2(rect.left() + rect.width() * f, y)], Stroke::new(3.0, color));
    }

    /// Play/pause, time, seek bar and sound for a video slide.
    fn video_bar(&mut self, ctx: &egui::Context, rect: Rect, alpha: f32, out: &mut Vec<Cmd>) {
        let (Some(id), Some(v)) = (self.nav.current, self.current_video()) else { return };
        let (duration, paused) = (v.duration.max(0.0), self.paused);
        let (volume, muted) = self.audio();
        let h = VIDEO_BAR_HEIGHT;
        let bar = Rect::from_min_size(pos2(rect.left(), rect.bottom() - h), vec2(rect.width(), h));
        let mut t = self.seek_drag.unwrap_or(v.position).clamp(0.0, duration.max(0.0));
        let mut held = false;
        strip(ctx, Id::unique("video-bar"), bar, |ui| {
            ui.set_opacity(alpha);
            ui.painter().rect_filled(bar, CornerRadius::ZERO, Color32::from_black_alpha(170));
            ui.scope_builder(UiBuilder::new().max_rect(bar.shrink2(vec2(10.0, 0.0))).layout(Layout::left_to_right(Align::Center)), |ui| {
                let (icon, tip) = if paused { (Icon::Play, "Play (Space)") } else { (Icon::Pause, "Pause (Space)") };
                if icon_button(ui, icon, tip).clicked() {
                    out.push(Cmd::View(Action::TogglePause));
                }
                ui.label(RichText::new(format!("{} / {}", clock(t), clock(duration))).color(Color32::from_gray(210)).monospace());
                ui.add_space(8.0);
                ui.spacing_mut().slider_width = (ui.available_width() - 150.0).max(60.0);
                // Each file's seek bar is its own, so a drag ends with its
                // slide and never goes on in the next video's.
                let slider = egui::Slider::new(&mut t, 0.0..=duration.max(0.01)).show_value(false).trailing_fill(true);
                let seek = ui.push_id(("seek", id), |ui| ui.add(slider)).inner;
                // From the press on, moved or not.
                held = seek.dragged() || seek.is_pointer_button_down_on();
                if held && seek.changed() {
                    out.push(Cmd::View(Action::Seek(id, t, false)));
                } else if seek.drag_stopped() || (seek.changed() && !held) {
                    out.push(Cmd::View(Action::Seek(id, t, true)));
                } else if let Some(f) = tapped(&seek) {
                    out.push(Cmd::View(Action::Seek(id, f * duration, true)));
                }
                ui.add_space(8.0);
                let (icon, tip) = if muted { (Icon::Muted, "Sound on (M)") } else { (Icon::Sound, "Mute (M)") };
                if icon_button(ui, icon, tip).clicked() {
                    out.push(Cmd::View(Action::Mute));
                }
                if let Some(vol) = volume_slider(ui, volume) {
                    out.push(Cmd::View(Action::Volume(vol)));
                }
            });
        });
        self.seek_drag = held.then_some(t);
    }

    /// "Jump to…": a slider over the whole slideshow, above the video bar
    /// on a video slide.  It closes after a jump.
    fn scrubber_panel(&mut self, ctx: &egui::Context, rect: Rect, out: &mut Vec<Cmd>) {
        let n = self.src.coll.count(self.nav.mask);
        if n == 0 {
            return;
        }
        let bottom = rect.bottom() - if self.current_video().is_some() { VIDEO_BAR_HEIGHT } else { 0.0 };
        let panel = Rect::from_min_size(pos2(rect.left(), bottom - SCRUBBER_HEIGHT), vec2(rect.width(), SCRUBBER_HEIGHT));
        strip(ctx, Id::unique("scrubber"), panel, |ui| {
            ui.painter().rect_filled(panel, CornerRadius::ZERO, Color32::from_black_alpha(190));
            let inner = panel.shrink2(vec2(16.0, 8.0));
            ui.scope_builder(UiBuilder::new().max_rect(inner).layout(Layout::top_down(Align::Min)), |ui| {
                let mut k = self.scrub.or_else(|| self.position()).unwrap_or(0).min(n - 1);
                let name = self.src.coll.at_rank(k, self.nav.mask).map(|id| self.src.coll.name(id).to_owned()).unwrap_or_default();
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_button(ui, Icon::Close, "Close (G or Esc)").clicked() {
                            out.push(Cmd::View(Action::ToggleScrubber));
                        }
                        let label = format!("{} / {}   {name}", store::group(k + 1), store::group(n));
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(egui::Label::new(RichText::new(label).color(Color32::from_gray(220))).truncate());
                        });
                    });
                });
                ui.spacing_mut().slider_width = inner.width();
                let r = ui.add(egui::Slider::new(&mut k, 0..=n - 1).show_value(false).trailing_fill(true));
                if r.dragged() {
                    self.scrub = Some(k);
                }
                if let Some(f) = tapped(&r) {
                    k = (f * (n - 1) as f64).round() as usize;
                }
                if r.drag_stopped() || (r.changed() && !r.dragged()) || tapped(&r).is_some() {
                    self.scrub = None;
                    out.push(Cmd::View(Action::JumpRank(k)));
                    out.push(Cmd::View(Action::ToggleScrubber));
                }
            });
        });
    }

    fn draw_toast(&self, ctx: &egui::Context, rect: Rect) {
        let Some((msg, _)) = &self.toast else { return };
        // Above the video bar and the scrubber, where they may show.
        let mut bottom = 36.0;
        if self.current_video().is_some() {
            bottom += VIDEO_BAR_HEIGHT;
        }
        if self.scrubber {
            bottom += SCRUBBER_HEIGHT;
        }
        let p = ctx.layer_painter(egui::LayerId::new(Order::Tooltip, Id::unique("toast")));
        let (frame, at, galley) = toast_layout(&p, rect, msg.clone(), rect.bottom() - bottom);
        p.rect_filled(frame, CornerRadius::same(14), Color32::from_black_alpha(200));
        p.galley(at, galley, Color32::PLACEHOLDER);
    }
}

/// A toast's box in `rect`, centred with its foot at `foot`, and its text
/// and where that goes.  The text wraps to the window, every row centred,
/// so the end of a long message (what went wrong, and what to do) is never
/// cut off.  A toast too tall to sit above `foot` comes down over the bars
/// there; one taller than the window ends in "…".
fn toast_layout(p: &egui::Painter, rect: Rect, msg: String, foot: f32) -> (Rect, Pos2, Arc<Galley>) {
    let pad = vec2(16.0, 8.0);
    let font = FontId::proportional(14.0);
    let room = rect.height() - 2.0 * (MESSAGE_MARGIN + pad.y);
    let rows = room / p.fonts_mut(|f| f.row_height(&font));
    let mut job = LayoutJob::simple(msg, font, Color32::from_gray(235), (rect.width() - 2.0 * (MESSAGE_MARGIN + pad.x)).max(48.0));
    // The rows are centred on x = 0.
    job.halign = Align::Center;
    job.wrap.max_rows = (rows as usize).max(1);
    let galley = p.layout_job(job);
    let size = galley.size() + 2.0 * pad;
    let top = (foot - size.y).max(rect.top() + MESSAGE_MARGIN);
    let frame = Rect::from_min_size(pos2(rect.center().x - size.x / 2.0, top), size);
    (frame, pos2(rect.center().x, top + pad.y), galley)
}

/// A message's title and detail laid out in `rect`, and where each goes.
/// Both wrap to the window, every row centred.  A one-line title sits just
/// above the middle and a longer one grows upwards; the detail (which may
/// say several things, one a line) starts just below and grows downwards,
/// so neither ever covers the other.  What does not fit before the top bar
/// or the foot of the window ends in "…".
fn message_layout(p: &egui::Painter, rect: Rect, title: String, detail: String) -> [(Pos2, Arc<Galley>); 2] {
    let width = (rect.width() - 2.0 * MESSAGE_MARGIN).max(48.0);
    let block = |text: String, size: f32, grey: u8, room: f32| {
        let font = FontId::proportional(size);
        let rows = room / p.fonts_mut(|f| f.row_height(&font));
        let mut job = LayoutJob::simple(text, font, Color32::from_gray(grey), width);
        // The rows are centred on x = 0.
        job.halign = Align::Center;
        job.wrap.max_rows = (rows as usize).max(1);
        p.layout_job(job)
    };
    let mid = rect.center();
    let below = mid.y + 8.0;
    let title = block(title, 20.0, 220, mid.y - rect.top() - BAR_HEIGHT);
    let detail = block(detail, 14.0, 140, rect.bottom() - MESSAGE_MARGIN - below);
    [(pos2(mid.x, mid.y - title.size().y), title), (pos2(mid.x, below), detail)]
}

/// A strip of controls over the slide, in a layer of its own and exactly
/// at `rect`: egui takes the pointer there, and the slide everywhere else.
/// egui would keep the area on screen, sized at first by a guess (600 by
/// 400) and then by what was laid out in it, from where that moved it to:
/// a strip at the window's foot would rise and stay a tall, invisible pane
/// over the picture, taking its clicks and wheel.  Below menus and panels,
/// also when it comes up after them.
fn strip(ctx: &egui::Context, id: Id, rect: Rect, add: impl FnOnce(&mut egui::Ui)) {
    egui::Area::new(id).fixed_pos(rect.min).default_size(rect.size()).constrain(false).order(Order::Middle).show(ctx, |ui| {
        ui.set_min_size(rect.size());
        add(ui);
    });
}

/// The folders `way` leads through in one line, without the first ones where
/// all do not fit: the last says the most.
fn shorten_way(way: &[String], fits: impl Fn(&str) -> bool) -> String {
    let from = |i: usize| format!("{}{}", if i > 0 { "… › " } else { "" }, way[i..].join(" › "));
    (0..way.len()).map(from).find(|text| fits(text)).unwrap_or_else(|| way.last().cloned().unwrap_or_default())
}

fn menu_item(ui: &mut egui::Ui, out: &mut Vec<Cmd>, label: &str, key: &str, cmd: Cmd) {
    if ui.add(egui::Button::new(label).shortcut_text(key)).clicked() {
        out.push(cmd);
        ui.close();
    }
}

#[derive(Clone, Copy)]
pub enum Icon {
    /// The window's close button.
    Close,
    /// The same cross, for taking something off a list.
    Remove,
    Home,
    Menu,
    Fullscreen,
    Minimize,
    Pause,
    Play,
    Sound,
    Muted,
    Folder,
    List,
    Picture,
    Prev,
    Next,
    /// Open in another app.
    Open,
    Delete,
    Undo,
    /// A phone, with a dot while the phone view is on.
    Phone {
        on: bool,
    },
}

/// A flat button with a drawn icon (crisp at any scale, no font needed).
/// Tab stops on it, and shows it lit and outlined.
pub fn icon_button(ui: &mut egui::Ui, icon: Icon, tip: &str) -> egui::Response {
    icon_button_sensing(ui, icon, tip, Sense::click())
}

fn icon_button_sensing(ui: &mut egui::Ui, icon: Icon, tip: &str, sense: Sense) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 28.0), sense);
    let resp = resp.on_hover_text(tip);
    let lit = resp.hovered() || resp.has_focus();
    if lit {
        let fill = if matches!(icon, Icon::Close) { Color32::from_rgb(196, 43, 28) } else { Color32::from_white_alpha(28) };
        ui.painter().rect_filled(rect, CornerRadius::same(4), fill);
    }
    if resp.has_focus() {
        ui.painter().rect_stroke(rect, CornerRadius::same(4), ui.visuals().selection.stroke, egui::StrokeKind::Inside);
    }
    paint_icon(ui.painter(), icon, rect.center(), if lit { Color32::WHITE } else { Color32::from_gray(215) });
    resp
}

/// An icon button that is greyed out and takes no click unless `enabled`.
/// Returns whether it was clicked.
pub fn icon_button_enabled(ui: &mut egui::Ui, icon: Icon, tip: &str, enabled: bool) -> bool {
    ui.add_enabled_ui(enabled, |ui| icon_button(ui, icon, tip).on_disabled_hover_text(tip)).inner.clicked()
}

/// An icon to go before a button's or a label's text.
pub fn icon_atom(icon: Icon) -> egui::Atom<'static> {
    egui::Atom::paint(vec2(18.0, 18.0), move |ui, args| paint_icon(ui.painter(), icon, args.rect.center(), args.fallback_text_color))
}

/// Draw `icon` centred on `m`.
pub fn paint_icon(p: &egui::Painter, icon: Icon, m: Pos2, c: Color32) {
    let s = 5.5;
    let st = Stroke::new(1.4, c);
    match icon {
        Icon::Close | Icon::Remove => {
            // Smaller, for it is not to be taken for the panel's own.
            let s = if matches!(icon, Icon::Remove) { 4.0 } else { s };
            p.line_segment([m + vec2(-s, -s), m + vec2(s, s)], st);
            p.line_segment([m + vec2(s, -s), m + vec2(-s, s)], st);
        }
        Icon::Home => {
            p.line(vec![m + vec2(-7.0, -0.5), m + vec2(0.0, -7.0), m + vec2(7.0, -0.5)], st);
            p.line(vec![m + vec2(-5.0, -2.0), m + vec2(-5.0, 6.5), m + vec2(5.0, 6.5), m + vec2(5.0, -2.0)], st);
            p.line(vec![m + vec2(-1.5, 6.5), m + vec2(-1.5, 2.5), m + vec2(1.5, 2.5), m + vec2(1.5, 6.5)], st);
        }
        Icon::Menu => {
            for y in [-4.0, 0.0, 4.0] {
                p.line_segment([m + vec2(-s, y), m + vec2(s, y)], st);
            }
        }
        Icon::Minimize => {
            p.line_segment([m + vec2(-s, 0.5), m + vec2(s, 0.5)], st);
        }
        Icon::Fullscreen => {
            for (x, y) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                let corner = m + vec2(x * s, y * s);
                p.line_segment([corner, corner - vec2(x * 3.5, 0.0)], st);
                p.line_segment([corner, corner - vec2(0.0, y * 3.5)], st);
            }
        }
        Icon::Pause => {
            for x in [-4.0, 1.0] {
                p.rect_filled(Rect::from_min_size(m + vec2(x, -6.0), vec2(3.0, 12.0)), CornerRadius::same(1), c);
            }
        }
        Icon::Sound | Icon::Muted => {
            p.rect_filled(Rect::from_min_max(m + vec2(-7.0, -2.5), m + vec2(-4.0, 2.5)), CornerRadius::ZERO, c);
            let body = vec![m + vec2(-4.0, -2.5), m + vec2(0.0, -6.0), m + vec2(0.0, 6.0), m + vec2(-4.0, 2.5)];
            p.add(egui::Shape::convex_polygon(body, c, Stroke::NONE));
            if matches!(icon, Icon::Muted) {
                p.line_segment([m + vec2(3.0, -3.0), m + vec2(8.0, 3.0)], st);
                p.line_segment([m + vec2(8.0, -3.0), m + vec2(3.0, 3.0)], st);
            } else {
                p.line(vec![m + vec2(2.5, -3.0), m + vec2(3.8, 0.0), m + vec2(2.5, 3.0)], st);
                p.line(vec![m + vec2(5.0, -5.5), m + vec2(7.0, 0.0), m + vec2(5.0, 5.5)], st);
            }
        }
        Icon::Play => {
            p.add(egui::Shape::convex_polygon(vec![m + vec2(-4.0, -6.5), m + vec2(6.5, 0.0), m + vec2(-4.0, 6.5)], c, Stroke::NONE));
        }
        Icon::Folder => {
            let outline = [(-7.0, -5.0), (-2.5, -5.0), (-1.0, -3.0), (7.0, -3.0), (7.0, 5.5), (-7.0, 5.5)];
            p.add(egui::Shape::closed_line(outline.iter().map(|&(x, y)| m + vec2(x, y)).collect(), st));
        }
        Icon::List => {
            p.rect_stroke(
                Rect::from_min_max(m + vec2(-5.5, -7.0), m + vec2(5.5, 7.0)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Middle,
            );
            for y in [-3.0, 0.0, 3.0] {
                p.line_segment([m + vec2(-3.0, y), m + vec2(3.0, y)], st);
            }
        }
        Icon::Picture => {
            p.rect_stroke(
                Rect::from_min_max(m + vec2(-7.0, -5.5), m + vec2(7.0, 5.5)),
                CornerRadius::same(1),
                st,
                egui::StrokeKind::Middle,
            );
            p.line(vec![m + vec2(-5.0, 3.5), m + vec2(-1.5, -0.5), m + vec2(1.5, 2.5), m + vec2(3.0, 1.0), m + vec2(5.0, 3.5)], st);
            p.circle_filled(m + vec2(3.0, -2.5), 1.3, c);
        }
        Icon::Prev | Icon::Next => {
            // A triangle against a bar, pointing the way it goes.
            let d = if matches!(icon, Icon::Next) { 1.0 } else { -1.0 };
            p.add(egui::Shape::convex_polygon(
                vec![m + vec2(-d * 5.0, -6.0), m + vec2(d * 3.5, 0.0), m + vec2(-d * 5.0, 6.0)],
                c,
                Stroke::NONE,
            ));
            p.rect_filled(Rect::from_center_size(m + vec2(d * 6.0, 0.0), vec2(2.0, 12.0)), CornerRadius::ZERO, c);
        }
        Icon::Open => {
            // A window with an arrow out of its top right corner.
            let frame = [(-0.5, -5.0), (-6.0, -5.0), (-6.0, 6.0), (5.0, 6.0), (5.0, 0.5)];
            p.line(frame.map(|(x, y)| m + vec2(x, y)).to_vec(), st);
            p.line_segment([m + vec2(-1.0, 1.0), m + vec2(6.5, -6.5)], st);
            p.line(vec![m + vec2(2.0, -6.5), m + vec2(6.5, -6.5), m + vec2(6.5, -2.0)], st);
        }
        Icon::Delete => {
            // A bin: lid, handle, and a body with two ribs.
            p.line_segment([m + vec2(-6.5, -4.5), m + vec2(6.5, -4.5)], st);
            p.line(vec![m + vec2(-2.0, -4.5), m + vec2(-2.0, -6.5), m + vec2(2.0, -6.5), m + vec2(2.0, -4.5)], st);
            p.line(vec![m + vec2(-5.0, -4.5), m + vec2(-4.0, 7.0), m + vec2(4.0, 7.0), m + vec2(5.0, -4.5)], st);
            for x in [-1.5, 1.5] {
                p.line_segment([m + vec2(x, -2.0), m + vec2(x, 4.5)], st);
            }
        }
        Icon::Undo => {
            // An arrow back to the left that comes round from below.
            p.line(vec![m + vec2(-3.0, -5.5), m + vec2(-6.5, -2.0), m + vec2(-3.0, 1.5)], st);
            let mut arc = vec![m + vec2(-6.5, -2.0)];
            arc.extend((0..=12).map(|k| {
                let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * k as f32 / 12.0;
                m + vec2(1.5 + 4.0 * a.cos(), 2.0 + 4.0 * a.sin())
            }));
            arc.push(m + vec2(-3.5, 6.0));
            p.line(arc, st);
        }
        Icon::Phone { on } => {
            let body = Rect::from_min_max(m + vec2(-4.5, -7.5), m + vec2(4.5, 7.5));
            p.rect_stroke(body, CornerRadius::same(2), st, egui::StrokeKind::Middle);
            p.line_segment([m + vec2(-1.5, 5.0), m + vec2(1.5, 5.0)], st);
            if on {
                p.circle_filled(m + vec2(5.5, -6.5), 3.0, ACCENT);
            }
        }
    }
}

/// Close, fullscreen and minimise, right to left.  Tab passes them by:
/// Enter on the start screen must never close the window, and the keys
/// do all three.
pub fn window_buttons(ui: &mut egui::Ui, out: &mut Vec<Cmd>, fullscreen: bool) {
    let button = |ui: &mut egui::Ui, icon, tip| icon_button_sensing(ui, icon, tip, Sense::CLICK).clicked();
    if button(ui, Icon::Close, "Close") {
        out.push(Cmd::Close);
    }
    let tip = if fullscreen { "Leave fullscreen (Esc)" } else { "Fullscreen (F11)" };
    if button(ui, Icon::Fullscreen, tip) {
        out.push(Cmd::Fullscreen);
    }
    if !fullscreen && button(ui, Icon::Minimize, "Minimise") {
        out.push(Cmd::Minimize);
    }
}

/// The volume the slider was dragged or tapped to, if it was.
fn volume_slider(ui: &mut egui::Ui, volume: f64) -> Option<f64> {
    ui.spacing_mut().slider_width = 80.0;
    let mut vol = volume;
    let r = ui.add(egui::Slider::new(&mut vol, 0.0..=100.0).show_value(false)).on_hover_text(format!("Volume {vol:.0}"));
    if r.changed() { Some(vol) } else { tapped(&r).map(|f| f * 100.0) }
}

/// Whether `r` was double-clicked, both clicks on it.  egui counts clicks on
/// the pointer, whatever they hit, so a click on a button, or on the screen
/// before, and then one on `r` would be a double-click too.
pub fn double_clicked(r: &egui::Response) -> bool {
    if !r.clicked() {
        return false;
    }
    let (id, now) = (r.id.with("clicked at"), r.ctx.input(|i| i.time));
    let before: Option<f64> = r.ctx.data_mut(|d| d.get_temp_mut_or(id, None).replace(now));
    let delay = r.ctx.options(|o| o.input_options.max_double_click_delay);
    r.double_clicked() && before.is_some_and(|t| now - t < delay)
}

/// Where along a slider a tap landed (0..=1), for taps so quick that press
/// and release arrive in one frame, which `Slider` does not see as a change.
/// Only a tap on the slider itself: not a click on a menu item over it.  A
/// lifted finger leaves no pointer, so the tap is where the pointer acted.
fn tapped(r: &egui::Response) -> Option<f64> {
    if r.changed() || r.dragged() || r.drag_stopped() || !r.contains_pointer() {
        return None;
    }
    let p = r.ctx.input(|i| i.pointer.primary_clicked().then(|| i.pointer.interact_pos()).flatten())?;
    let x = r.rect.shrink2(vec2(r.rect.height() / 2.0, 0.0));
    r.rect.contains(p).then(|| (((p.x - x.left()) / x.width().max(1.0)) as f64).clamp(0.0, 1.0))
}

/// "1:05" or "1:02:03".
pub fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// Where an image under the pointer moves when zooming by `factor` about
/// `anchor`: the point under the pointer stays put.
pub fn zoom_pan(pan: Vec2, center: Pos2, anchor: Pos2, factor: f32) -> Vec2 {
    let image_center = center + pan;
    let moved = anchor - (anchor - image_center) * factor;
    moved - center
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::viewer::tests::{folder, scanned, shown, viewer};

    /// Run `ui` for a few frames in a window of `size`, as the event loop
    /// does, with the pointer at `at`.
    fn frames(ctx: &egui::Context, size: Vec2, at: Pos2, mut ui: impl FnMut(&mut egui::Ui)) {
        for _ in 0..4 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                events: vec![egui::Event::PointerMoved(at)],
                ..Default::default()
            };
            let _ = ctx.run_ui(input, &mut ui);
        }
    }

    /// The text `ui` draws in a window of `size` below the top bar, and
    /// where.
    fn texts(size: Vec2, mut ui: impl FnMut(&mut egui::Ui)) -> Vec<(Arc<Galley>, Rect)> {
        let ctx = egui::Context::default();
        let input = || egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), ..Default::default() };
        let _ = ctx.run_ui(input(), &mut ui);
        let shapes = ctx.run_ui(input(), &mut ui).shapes;
        let drawn = shapes.into_iter().filter_map(|c| match c.shape {
            egui::Shape::Text(t) => Some((t.galley.clone(), t.visual_bounding_rect())),
            _ => None,
        });
        drawn.filter(|(_, r)| r.top() >= BAR_HEIGHT).collect()
    }

    #[test]
    fn a_long_way_leaves_out_its_first_folders() {
        let way = ["Travel", "Italy", "Rome"].map(String::from);
        let at_most = |n: usize| shorten_way(&way, |text| text.chars().count() <= n);
        assert_eq!(at_most(30), "Travel › Italy › Rome");
        assert_eq!(at_most(20), "… › Italy › Rome");
        assert_eq!(at_most(10), "… › Rome");
        // The last on its own, to be cut at its end.
        assert_eq!(at_most(3), "Rome");
        assert_eq!(shorten_way(&[], |_| true), "");
    }

    #[test]
    fn why_a_folder_shows_nothing_is_wrapped_whole_under_the_title() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("s1")).unwrap();
        image::GrayImage::new(8, 8).save(dir.path().join("s1/a.png")).unwrap();
        // Without its subfolders, which hold the only picture.
        let mut v = viewer(dir.path(), Sort::Name, "a.png");
        scanned(&mut v);
        v.src.coll.stats.online_only = 1;
        v.src.coll.stats.skipped = 2;
        let why = v.src.coll.stats.why_empty().unwrap();
        assert_eq!(why.lines().count(), 3);
        for size in [vec2(360.0, 240.0), vec2(1280.0, 800.0)] {
            let drawn = texts(size, |ui| v.ui(ui, &mut Vec::new(), WinState::default()));
            let all: String = drawn.iter().map(|(g, _)| g.text()).collect::<Vec<_>>().join("\n");
            assert_eq!(all, format!("No images or videos found\n{why}"), "at {size:?}");
            let window = Rect::from_min_size(Pos2::ZERO, size);
            for (i, (g, r)) in drawn.iter().enumerate() {
                assert!(window.contains_rect(*r) && !g.elided, "{:?} at {r:?} in {size:?}", g.text());
                for (_, other) in &drawn[i + 1..] {
                    assert!(r.bottom() <= other.top(), "{r:?} over {other:?} in {size:?}");
                }
            }
        }
    }

    #[test]
    fn a_message_fits_the_window_however_long() {
        let path = format!("/home/someone/{}/Photos", "A_folder_name_with_no_spaces_in_it".repeat(8));
        let long = format!("Cannot show {}", "IMG_0001_".repeat(5));
        let size = vec2(360.0, 240.0);
        let window = Rect::from_min_size(Pos2::ZERO, size);
        let mut placed = None;
        let _ = texts(size, |ui| {
            let detail = [path.as_str(); 8].join("\n");
            placed = Some(message_layout(ui.painter(), window, long.clone(), detail).map(|(at, g)| (g.rect.translate(at.to_vec2()), g)));
        });
        let [(title_at, title), (detail_at, detail)] = placed.unwrap();
        assert!(title.rows.len() > 1 && detail.rows.len() > 1);
        // Too much to show whole: cut short at the foot, never past it.
        assert!(detail.elided && !title.elided);
        assert!(window.contains_rect(title_at) && window.contains_rect(detail_at), "{title_at:?} {detail_at:?}");
        assert!(title_at.top() >= BAR_HEIGHT && title_at.bottom() <= detail_at.top());
    }

    #[test]
    fn a_toast_is_wrapped_whole_inside_the_window() {
        let name = "IMG_20230715_123456_family_trip_to_the_mountains.jpg";
        let restore = format!("Could not restore {name}: a file with that name is already there — Ctrl+Z to try again");
        let long = "Something went wrong, and this is why. ".repeat(8);
        let dir = folder();
        let mut v = viewer(dir.path(), Sort::Name, "a.png");
        shown(&mut v);
        // The toast goes above the scrubber.
        v.apply(Action::ToggleScrubber);
        for size in [vec2(360.0, 240.0), vec2(1280.0, 800.0)] {
            let window = Rect::from_min_size(Pos2::ZERO, size);
            for msg in [&restore, &long] {
                v.toast(msg.clone());
                let ctx = egui::Context::default();
                let input = || egui::RawInput { screen_rect: Some(window), ..Default::default() };
                let mut ui = |ui: &mut egui::Ui| v.ui(ui, &mut Vec::new(), WinState::default());
                let _ = ctx.run_ui(input(), &mut ui);
                let shapes = ctx.run_ui(input(), &mut ui).shapes;
                let toast = shapes.into_iter().find_map(|c| match c.shape {
                    egui::Shape::Text(t) if t.galley.text() == msg.as_str() => Some((t.galley.clone(), t.visual_bounding_rect())),
                    _ => None,
                });
                let (galley, at) = toast.expect("the toast drawn");
                assert!(window.contains_rect(at) && !galley.elided, "{msg:?} at {at:?} in {size:?}");
                let ctx = egui::Context::default();
                let _ = ctx.run_ui(input(), |ui| {
                    let (frame, ..) = toast_layout(ui.painter(), window, msg.clone(), size.y - 100.0);
                    assert!(window.shrink(MESSAGE_MARGIN).contains_rect(frame), "{frame:?} in {size:?}");
                });
            }
        }
        // Short, it sits just above what it was asked to.
        let ctx = egui::Context::default();
        let window = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0));
        let _ = ctx.run_ui(egui::RawInput { screen_rect: Some(window), ..Default::default() }, |ui| {
            let (frame, at, galley) = toast_layout(ui.painter(), window, "Paused".into(), 700.0);
            assert_eq!((frame.bottom(), frame.center().x, galley.rows.len()), (700.0, 640.0, 1));
            assert!(frame.contains_rect(galley.rect.translate(at.to_vec2())));
        });
    }

    #[test]
    fn a_strip_at_the_foot_of_the_window_is_its_own_size() {
        let ctx = egui::Context::default();
        let id = Id::unique("video-bar");
        for size in [vec2(1280.0, 800.0), vec2(360.0, 240.0), vec2(1000.0, 700.0)] {
            let bar = Rect::from_min_max(pos2(0.0, size.y - VIDEO_BAR_HEIGHT), size.to_pos2());
            // Laid out in the window's coordinates, as the video bar is.
            frames(&ctx, size, Pos2::ZERO, |ui| {
                strip(ui.ctx(), id, bar, |ui| {
                    let row = UiBuilder::new().max_rect(bar.shrink2(vec2(10.0, 0.0))).layout(Layout::left_to_right(Align::Center));
                    ui.scope_builder(row, |ui| {
                        icon_button(ui, Icon::Play, "Play");
                        ui.add(egui::Slider::new(&mut 1.0, 0.0..=10.0).show_value(false));
                    });
                })
            });
            assert_eq!(ctx.memory(|m| m.area_rect(id)), Some(bar), "at {size:?}");
        }
    }

    #[test]
    fn a_tap_on_the_volume_sets_it_but_a_click_on_a_menu_over_it_does_not() {
        // A touch screen sends the press and the release in one frame, and
        // then takes the pointer away.
        let size = vec2(400.0, 100.0);
        let slot = Rect::from_min_size(pos2(100.0, 40.0), vec2(200.0, 20.0));
        let at = pos2(140.0, 50.0);
        let press =
            |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        let click = vec![egui::Event::PointerMoved(at), press(true), press(false)];
        let tap = [click.clone(), vec![egui::Event::PointerGone]].concat();
        for (events, menu) in [(&click, false), (&tap, false), (&click, true), (&tap, true)] {
            let ctx = egui::Context::default();
            let (set, chosen) = (std::cell::Cell::new(None), std::cell::Cell::new(false));
            let mut ui = |ui: &mut egui::Ui| {
                set.set(ui.scope_builder(UiBuilder::new().max_rect(slot), |ui| volume_slider(ui, 100.0)).inner);
                if menu {
                    // An item of a menu open over the slider.
                    let item = egui::Area::new(Id::unique("menu")).order(Order::Foreground).fixed_pos(pos2(120.0, 30.0));
                    item.show(ui.ctx(), |ui| chosen.set(ui.add_sized(vec2(100.0, 40.0), egui::Button::new("Delete")).clicked()));
                }
            };
            let input = |events| egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), events, ..Default::default() };
            for _ in 0..4 {
                let _ = ctx.run_ui(input(vec![egui::Event::PointerGone]), &mut ui);
            }
            assert_eq!(set.get(), None);
            let _ = ctx.run_ui(input(events.clone()), &mut ui);
            let case = (events.len(), menu);
            assert_eq!(chosen.get(), menu, "{case:?}");
            if menu {
                assert_eq!(set.get(), None, "{case:?}");
            } else {
                assert!(set.get().is_some_and(|v| (40.0..60.0).contains(&v)), "{:?} {case:?}", set.get());
            }
        }
    }

    #[test]
    fn controls_that_come_up_under_a_panel_stay_under_it() {
        let size = vec2(400.0, 300.0);
        let bar = Rect::from_min_size(Pos2::ZERO, vec2(size.x, BAR_HEIGHT));
        let at = bar.center();
        let button =
            |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        let ctx = egui::Context::default();
        let frame = |controls: bool, events: Vec<egui::Event>| {
            let (mut deleted, mut closed) = (false, false);
            let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), events, ..Default::default() };
            let _ = ctx.run_ui(input, |ui| {
                if controls {
                    let delete = |ui: &mut egui::Ui| deleted |= ui.add_sized(bar.size(), egui::Button::new("Delete")).clicked();
                    strip(ui.ctx(), Id::unique("bar"), bar, delete);
                }
                let panel = egui::Modal::new(Id::unique("panel")).show(ui.ctx(), |ui| ui.label("Panel"));
                closed |= panel.backdrop_response.clicked();
            });
            (deleted, closed)
        };
        for _ in 0..3 {
            frame(false, Vec::new());
        }
        // The pointer moves: the controls come up.
        for _ in 0..3 {
            frame(true, vec![egui::Event::PointerMoved(at)]);
        }
        frame(true, vec![button(true)]);
        assert_eq!(frame(true, vec![button(false)]), (false, true));
    }

    #[test]
    fn the_controls_take_the_pointer_only_where_they_are() {
        let dir = folder();
        let mut v = viewer(dir.path(), Sort::Name, "a.png");
        shown(&mut v);
        v.apply(Action::ToggleScrubber);
        for size in [vec2(1280.0, 800.0), vec2(360.0, 240.0)] {
            let ctx = egui::Context::default();
            let mut over = |at: Pos2| {
                frames(&ctx, size, at, |ui| v.ui(ui, &mut Vec::new(), WinState::default()));
                ctx.egui_wants_pointer_input()
            };
            let foot = size.y - SCRUBBER_HEIGHT;
            assert!(over(pos2(size.x / 2.0, BAR_HEIGHT - 2.0)));
            assert!(over(pos2(size.x / 2.0, foot + 2.0)));
            // Between them, the clicks and the wheel are the slide's.
            for y in [BAR_HEIGHT + 1.0, (BAR_HEIGHT + foot) / 2.0, foot - 1.0] {
                for x in [1.0, size.x / 2.0, size.x - 1.0] {
                    assert!(!over(pos2(x, y)), "({x}, {y}) at {size:?}");
                }
            }
        }
    }
}
