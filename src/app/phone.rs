//! "Play on phone": the web view (see `serve`) run by the window, and the
//! panel that shows its link as a QR code.  Nothing listens on the network
//! before the user first asks for it, and it ends with the app.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{Align, Color32, CornerRadius, Layout, RichText, vec2};
use qrcode::{Color, EcLevel, QrCode};

use super::Cmd;
use super::chrome::{ACCENT, Icon, icon_button};
use super::ops::open_clipboard;
use super::picker::reveal;
use crate::collection::Sort;
use crate::serve::{Device, Link, PhoneView};
use crate::store::{self, Session, Settings, Store};

/// What the button and the panel's own buttons ask for.
#[derive(Clone, Debug, PartialEq)]
pub enum Ask {
    /// Turn the phone view on and show its link.
    Show,
    /// Close the panel; the phone view stays on.
    Close,
    TurnOff,
    /// Show the link for another of the computer's networks.
    Network(usize),
    CopyLink,
    /// Make a new link, and end the old one.
    NewLink,
    /// Play here what a phone plays, from its slide.
    Here(Box<Session>),
}

/// The computer stays awake this long after a phone last asked for something,
/// so that one that was locked for a moment finds it.
const WATCHING: Duration = Duration::from_secs(5 * 60);

const RED: Color32 = Color32::from_rgb(240, 120, 110);

#[derive(Default)]
pub struct Phone {
    view: Option<PhoneView>,
    panel: Option<Panel>,
    /// See `ops::open_clipboard`.
    clipboard: Option<arboard::Clipboard>,
}

struct Panel {
    /// The slideshow the link opens; without one, the list.
    playing: Option<String>,
    /// One at least, or why there is none.
    links: Result<Vec<Link>, String>,
    at: usize,
    /// The link at `at` as a QR code, a pixel to a module.
    code: Option<egui::TextureHandle>,
    /// Why there is no new link.
    problem: Option<String>,
    since: Instant,
    /// Opening the panel paused the slideshow.
    paused: bool,
    copied: bool,
}

/// The slideshow on screen when the panel opens.
pub struct Playing {
    pub name: String,
    pub source: PathBuf,
    pub sort: Sort,
    /// It was paused for the panel.
    pub paused: bool,
}

impl Phone {
    pub fn panel_open(&self) -> bool {
        self.panel.is_some()
    }

    pub fn is_on(&self) -> bool {
        self.view.as_ref().is_some_and(PhoneView::is_on)
    }

    /// Whether someone watches on a phone, for whom the computer must not
    /// go to sleep.
    pub fn watched(&self) -> bool {
        self.view.as_ref().filter(|v| v.is_on()).and_then(PhoneView::asked).is_some_and(|t| t.elapsed() < WATCHING)
    }

    /// A phone began to play what is on screen since the panel opened.
    fn taken_over(&self) -> bool {
        self.view.as_ref().zip(self.panel.as_ref()).is_some_and(|(v, p)| v.taken_over(p.since))
    }

    /// Turn the phone view on and open the panel.
    pub fn show(&mut self, store: Option<&Store>, playing: Option<Playing>) {
        let paused = playing.as_ref().is_some_and(|p| p.paused);
        let name = playing.as_ref().map(|p| p.name.clone());
        let since = Instant::now();
        let links = self.turn_on(store, playing.map(|p| (p.source, p.sort)));
        if let Err(e) = &links {
            log::warn!("{e}");
        }
        self.panel = Some(Panel { playing: name, links, at: 0, code: None, problem: None, since, paused, copied: false });
    }

    fn turn_on(&mut self, store: Option<&Store>, play: Option<(PathBuf, Sort)>) -> Result<Vec<Link>, String> {
        if self.view.as_ref().is_some_and(PhoneView::failed) {
            self.view = None;
        }
        let view = match &mut self.view {
            Some(v) => v,
            none => {
                let store = store.ok_or("There is no settings folder, so there are no slideshows to show on a phone.")?;
                none.insert(PhoneView::start(store.clone())?)
            }
        };
        view.turn_on(play);
        links(view)
    }

    /// Close the panel.  Whether the slideshow it paused should go on: it
    /// stays paused if a phone has taken over.
    pub fn close(&mut self) -> bool {
        let go_on = !self.taken_over();
        self.panel.take().is_some_and(|p| p.paused) && go_on
    }

    pub fn turn_off(&self) {
        if let Some(v) = &self.view {
            v.turn_off();
        }
    }

    pub fn network(&mut self, at: usize) {
        if let Some(p) = &mut self.panel {
            (p.at, p.code, p.copied) = (at, None, false);
        }
    }

    pub fn new_link(&mut self) {
        if let (Some(v), Some(p)) = (&self.view, &mut self.panel) {
            match v.new_link() {
                Ok(()) => p.renew(links(v)),
                Err(e) => {
                    log::warn!("{e}");
                    p.problem = Some(e);
                }
            }
        }
    }

    pub fn copy_link(&mut self) {
        let Some(p) = &mut self.panel else { return };
        let Some(link) = p.link() else { return };
        match open_clipboard(&mut self.clipboard).and_then(|c| c.set_text(&link.url).map_err(|e| e.to_string())) {
            Ok(()) => p.copied = true,
            Err(e) => log::warn!("could not copy the link: {e}"),
        }
    }

    /// The panel, over everything else.
    pub fn ui(&mut self, ctx: &egui::Context, settings: &mut Settings, out: &mut Vec<Cmd>) {
        let Some(p) = &mut self.panel else { return };
        if let Some(v) = &self.view
            && p.link().is_some_and(|l| !v.works(l))
        {
            p.renew(links(v));
        }
        let devices = self.view.as_ref().map(PhoneView::devices).unwrap_or_default();
        // Phones come, move on and go.
        ctx.request_repaint_after(Duration::from_secs(1));
        let screen = ctx.content_rect().size();
        let margin = if screen.x < 480.0 || screen.y < 400.0 { 12.0 } else { 22.0 };
        let width = (screen.x - 2.0 * margin - 16.0).min(640.0);
        let frame = egui::Frame::new()
            .fill(Color32::from_gray(30))
            .stroke(egui::Stroke::new(1.0, Color32::from_gray(60)))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(margin);
        // An id of its own each time: no button keeps the focus from the last.
        let modal = egui::Modal::new(egui::Id::unique(("phone", p.since)))
            .frame(frame)
            .backdrop_color(Color32::from_black_alpha(170))
            .show(ctx, |ui| {
                ui.set_width(width);
                // Room to grow into: a phone more is a row more.
                ui.set_max_height(screen.y - 2.0 * margin - 16.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Play on phone").size(18.0).color(Color32::from_gray(240)));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_button(ui, Icon::Close, "Close (Esc)").clicked() {
                            out.push(Cmd::Phone(Ask::Close));
                        }
                    });
                });
                // In a small window it scrolls.
                let room = ui.available_height();
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_space(10.0);
                    p.body(ui, vec2(width, room), &devices, settings, out);
                });
            });
        if modal.backdrop_response.clicked() {
            out.push(Cmd::Phone(Ask::Close));
        }
    }
}

/// The links to `view`, one at least; without a network it goes off.
fn links(view: &PhoneView) -> Result<Vec<Link>, String> {
    let links = view.links();
    if links.is_empty() {
        // Not on unseen: no link is shown, and nothing here says so.
        view.turn_off();
        return Err("This computer is not on a network. Connect it to your Wi-Fi, then press Play on phone again.".into());
    }
    Ok(links)
}

impl Panel {
    fn link(&self) -> Option<&Link> {
        self.links.as_ref().ok()?.get(self.at)
    }

    /// Show other links, on the same network if that is still there.
    fn renew(&mut self, links: Result<Vec<Link>, String>) {
        self.at = self.at.min(links.as_ref().map_or(0, |l| l.len() - 1));
        (self.links, self.code, self.problem, self.copied) = (links, None, None, false);
    }

    fn body(&mut self, ui: &mut egui::Ui, room: egui::Vec2, devices: &[Device], settings: &mut Settings, out: &mut Vec<Cmd>) {
        const CODE: f32 = 232.0;
        const GAP: f32 = 22.0;
        if let Err(problem) = &self.links {
            ui.label(RichText::new(problem).color(RED));
            return;
        }
        // The code beside the rest, or above it in a narrow window.
        if room.x >= CODE + GAP + 220.0 {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = GAP;
                self.code(ui, CODE);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    self.details(ui, devices, settings, out);
                });
            });
        } else {
            // Whole on screen, to be scanned without scrolling.
            let side = CODE.min(room.x).min((room.y - 10.0).max(120.0));
            ui.vertical_centered(|ui| self.code(ui, side));
            ui.add_space(8.0);
            self.details(ui, devices, settings, out);
        }
    }

    /// The link as a QR code, black on white in any theme, its modules a
    /// whole number of the screen's pixels wide.
    fn code(&mut self, ui: &mut egui::Ui, side: f32) {
        if self.code.is_none()
            && let Some(image) = self.link().and_then(|l| qr(&l.url))
        {
            self.code = Some(ui.ctx().load_texture("phone-link", image, egui::TextureOptions::NEAREST));
        }
        let Some(code) = &self.code else { return };
        let ppp = ui.ctx().pixels_per_point();
        let modules = code.resolution()[0] as f32;
        let side = (side * ppp / modules).floor().max(1.0) * modules / ppp;
        ui.add(egui::Image::new((code.id(), vec2(side, side))).corner_radius(CornerRadius::same(4)).alt_text("The link as a QR code"));
    }

    fn details(&self, ui: &mut egui::Ui, devices: &[Device], settings: &mut Settings, out: &mut Vec<Cmd>) {
        let (Ok(links), Some(link)) = (&self.links, self.link()) else { return };
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.label(text("Scan with the phone's camera, on the same Wi-Fi."));
        ui.label(small(&match &self.playing {
            Some(name) => format!("“{name}” opens at this picture."),
            None => "Your recent slideshows open there.".into(),
        }));
        ui.add_space(4.0);
        ui.add(egui::Label::new(RichText::new(&link.url).size(12.0).color(ACCENT)).wrap_mode(egui::TextWrapMode::Wrap));
        ui.horizontal_wrapped(|ui| {
            for (label, tip, ask) in [
                (if self.copied { "Link copied" } else { "Copy link" }, "To send it to the phone", Ask::CopyLink),
                ("New link", "The old link stops working, also for phones connected now", Ask::NewLink),
                ("Turn off", "Phones can no longer connect", Ask::TurnOff),
            ] {
                if reveal(ui.button(label)).on_hover_text(tip).clicked() {
                    out.push(Cmd::Phone(ask));
                }
            }
        });
        if let Some(problem) = &self.problem {
            ui.label(RichText::new(problem).size(12.0).color(RED));
        }
        if links.len() > 1 {
            ui.horizontal_wrapped(|ui| {
                ui.label(small("Network"));
                let list = egui::ComboBox::from_id_salt("phone-network").selected_text(&link.network).show_ui(ui, |ui| {
                    for (i, l) in links.iter().enumerate() {
                        if ui.selectable_label(i == self.at, &l.network).clicked() {
                            out.push(Cmd::Phone(Ask::Network(i)));
                        }
                    }
                });
                list.response.on_hover_text("The one that the phone is on too");
            });
        }
        ui.separator();
        for d in devices {
            device(ui, d, out);
        }
        if devices.is_empty() {
            ui.label(small("No phone connected yet."));
            if cfg!(windows) {
                ui.label(small("If Windows asks about network access, choose Allow."));
            }
        }
        ui.separator();
        let before = settings.clone();
        if reveal(ui.checkbox(&mut settings.phones_can_delete, "Phones can delete files"))
            .on_hover_text("They go to this computer's Recycle Bin or Trash")
            .changed()
        {
            out.push(Cmd::SaveSettings(before));
        }
        ui.label(small("Anyone with the link can see your recent slideshows. Keep the app open while you watch."));
    }
}

fn text(s: &str) -> RichText {
    RichText::new(s).color(Color32::from_gray(225))
}

fn small(s: &str) -> RichText {
    RichText::new(s).size(12.0).color(Color32::from_gray(140))
}

/// A row for a connected device: what it is, and what it shows.
fn device(ui: &mut egui::Ui, d: &Device, out: &mut Vec<Cmd>) {
    ui.horizontal(|ui| {
        let (dot, _) = ui.allocate_exact_size(vec2(8.0, 8.0), egui::Sense::hover());
        ui.painter().circle_filled(dot.center(), 4.0, Color32::from_rgb(120, 210, 130));
        let name = ui.label(text(d.name));
        if let Some(a) = d.address {
            name.on_hover_text(a.to_string());
        }
        let Some(p) = &d.playing else {
            ui.label(small("choosing a slideshow"));
            return;
        };
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if reveal(ui.button("Continue here")).on_hover_text("Play it on this computer, from the phone's picture").clicked() {
                out.push(Cmd::Phone(Ask::Here(Box::new(p.clone()))));
            }
            ui.label(small(&format!("{}/{}", store::group(p.last_index.unwrap_or(0) + 1), store::group(p.total.unwrap_or(0)))));
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(small(&p.name())).truncate());
            });
        });
    });
}

/// Scanners need this much white, in modules, round the code.
const QUIET: usize = 4;

fn qr(link: &str) -> Option<egui::ColorImage> {
    let code = QrCode::with_error_correction_level(link, EcLevel::M).inspect_err(|e| log::warn!("no QR code: {e}")).ok()?;
    let side = code.width() + 2 * QUIET;
    let mut image = egui::ColorImage::filled([side, side], Color32::WHITE);
    for (i, &c) in code.to_colors().iter().enumerate() {
        if c == Color::Dark {
            image[(QUIET + i % code.width(), QUIET + i / code.width())] = Color32::BLACK;
        }
    }
    Some(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_is_the_link_with_a_white_margin() {
        let link = "http://192.168.100.200:8765/?k=uDDT3Ume-MOimRuSkexwOg&play";
        let image = qr(link).unwrap();
        let [w, h] = image.resolution();
        let code = QrCode::with_error_correction_level(link, EcLevel::M).unwrap();
        assert_eq!((w, h), (code.width() + 8, code.width() + 8));
        for y in 0..h {
            for x in 0..w {
                let inside = (QUIET..w - QUIET).contains(&x) && (QUIET..h - QUIET).contains(&y);
                let dark = inside && code[(x - QUIET, y - QUIET)] == Color::Dark;
                assert_eq!(image[(x, y)] == Color32::BLACK, dark, "{x} {y}");
            }
        }
    }

    #[test]
    fn a_slideshow_paused_for_the_panel_goes_on_unless_a_phone_came() {
        let panel = |paused| Phone {
            panel: Some(Panel {
                playing: None,
                links: Ok(vec![]),
                at: 0,
                code: None,
                problem: None,
                since: Instant::now(),
                paused,
                copied: false,
            }),
            ..Phone::default()
        };
        let mut phone = panel(true);
        assert!(phone.panel_open() && !phone.is_on() && !phone.watched());
        assert!(phone.close());
        assert!(!phone.panel_open());
        assert!(!phone.close(), "closed already");
        // Paused by the user before: it stays so.
        assert!(!panel(false).close());
    }

    #[test]
    fn without_a_settings_folder_the_panel_says_why() {
        let mut phone = Phone::default();
        phone.show(None, None);
        assert!(phone.panel.as_ref().is_some_and(|p| p.links.is_err()));
        assert!(!phone.is_on());
    }
}
