//! "Play on phone": the web view (see `serve`) run by the window, and the
//! panel that shows its link as a QR code.  Nothing listens on the network
//! before the user first asks for it, and it ends with the app.

use std::time::{Duration, Instant};

use egui::{Align, Color32, CornerRadius, Layout, RichText, vec2};
use qrcode::{Color, EcLevel, QrCode};

use super::Cmd;
use super::chrome::{ACCENT, Icon, icon_button};
use crate::collection::Sort;
use crate::media::loader::Wake;
use crate::serve::{Link, PhoneView};
use crate::store::Store;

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
}

/// A phone that asked for something this recently is still watching: a page
/// that plays saves its place, and one that shows the list asks for it again.
const WATCHING: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub struct Phone {
    view: Option<PhoneView>,
    panel: Option<Panel>,
    /// Kept, as on Linux a copied text lives only as long as this.
    clipboard: Option<arboard::Clipboard>,
}

struct Panel {
    /// The slideshow the link opens; without one, the list.
    playing: Option<String>,
    /// Or why the phone view could not start.
    links: Result<Vec<Link>, String>,
    at: usize,
    /// The link at `at` as a QR code, a pixel to a module.
    code: Option<egui::TextureHandle>,
    since: Instant,
    /// Opening the panel paused the slideshow.
    paused: bool,
    copied: bool,
}

/// The slideshow on screen when the panel opens.
pub struct Playing {
    pub name: String,
    pub source: std::path::PathBuf,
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

    /// A phone has come since the panel opened.
    fn connected(&self) -> bool {
        let asked = self.view.as_ref().and_then(PhoneView::asked);
        self.panel.as_ref().is_some_and(|p| asked.is_some_and(|t| t > p.since))
    }

    /// Turn the phone view on and open the panel.  `wake` brings the window
    /// round when a phone comes.
    pub fn show(&mut self, store: Option<&Store>, playing: Option<Playing>, wake: Wake) {
        let paused = playing.as_ref().is_some_and(|p| p.paused);
        let name = playing.as_ref().map(|p| p.name.clone());
        let since = Instant::now();
        let links = self.turn_on(store, playing.map(|p| (p.source, p.sort)), wake);
        if let Err(e) = &links {
            log::warn!("{e}");
        }
        self.panel = Some(Panel { playing: name, links, at: 0, code: None, since, paused, copied: false });
    }

    fn turn_on(&mut self, store: Option<&Store>, play: Option<(std::path::PathBuf, Sort)>, wake: Wake) -> Result<Vec<Link>, String> {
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
        view.turn_on(play, wake);
        Ok(view.links())
    }

    /// Close the panel.  Whether the slideshow it paused should go on: it
    /// stays paused if a phone has taken over.
    pub fn close(&mut self) -> bool {
        let go_on = !self.connected();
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

    pub fn copy_link(&mut self) {
        let Some(p) = &mut self.panel else { return };
        let Some(link) = p.link() else { return };
        let done = match &mut self.clipboard {
            Some(c) => c.set_text(&link.url),
            none => arboard::Clipboard::new().and_then(|c| none.insert(c).set_text(&link.url)),
        };
        match done {
            Ok(()) => p.copied = true,
            Err(e) => log::warn!("could not copy the link: {e}"),
        }
    }

    /// The panel, over everything else.
    pub fn ui(&mut self, ctx: &egui::Context, out: &mut Vec<Cmd>) {
        let connected = self.connected();
        let Some(p) = &mut self.panel else { return };
        let screen = ctx.content_rect().size();
        let margin = if screen.x < 480.0 || screen.y < 400.0 { 12.0 } else { 22.0 };
        let width = (screen.x - 2.0 * margin - 16.0).min(640.0);
        let frame = egui::Frame::new()
            .fill(Color32::from_gray(30))
            .stroke(egui::Stroke::new(1.0, Color32::from_gray(60)))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(margin);
        let modal =
            egui::Modal::new(egui::Id::unique("phone")).frame(frame).backdrop_color(Color32::from_black_alpha(170)).show(ctx, |ui| {
                ui.set_width(width);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Play on your phone").size(20.0).color(Color32::from_gray(240)));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_button(ui, Icon::Close, "Close (Esc)").clicked() {
                            out.push(Cmd::Phone(Ask::Close));
                        }
                    });
                });
                // In a small window it scrolls.
                let room = screen.y - 2.0 * margin - ui.min_rect().height() - 24.0;
                egui::ScrollArea::vertical().max_height(room).show(ui, |ui| {
                    ui.add_space(10.0);
                    p.body(ui, vec2(width, room), connected, out);
                });
            });
        if modal.backdrop_response.clicked() {
            out.push(Cmd::Phone(Ask::Close));
        }
    }
}

impl Panel {
    fn link(&self) -> Option<&Link> {
        self.links.as_ref().ok()?.get(self.at)
    }

    fn body(&mut self, ui: &mut egui::Ui, room: egui::Vec2, connected: bool, out: &mut Vec<Cmd>) {
        const CODE: f32 = 250.0;
        const GAP: f32 = 22.0;
        let problem = match &self.links {
            Err(e) => Some(e.as_str()),
            Ok(links) if links.is_empty() => {
                Some("This computer is not on a network. Connect it to your Wi-Fi, then press Play on phone again.")
            }
            Ok(_) => None,
        };
        if let Some(problem) = problem {
            ui.label(RichText::new(problem).color(Color32::from_rgb(240, 120, 110)));
            return;
        }
        // The code beside the steps, or above them in a narrow window.
        if room.x >= CODE + GAP + 220.0 {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = GAP;
                self.code(ui, CODE);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    self.steps(ui, connected, out);
                });
            });
        } else {
            // Whole on screen, to be scanned without scrolling.
            let side = CODE.min(room.x).min((room.y - 10.0).max(120.0));
            ui.vertical_centered(|ui| self.code(ui, side));
            ui.add_space(8.0);
            self.steps(ui, connected, out);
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

    fn steps(&self, ui: &mut egui::Ui, connected: bool, out: &mut Vec<Cmd>) {
        let (Ok(links), Some(link)) = (&self.links, self.link()) else { return };
        let text = |s: String| RichText::new(s).color(Color32::from_gray(225));
        let small = |s: &str| RichText::new(s).size(12.0).color(Color32::from_gray(140));
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.label(text("1.  Connect the phone to the same Wi-Fi as this computer.".into()));
        ui.label(text("2.  Point its camera at the code, and open the link.".into()));
        ui.add_space(2.0);
        ui.label(text(match &self.playing {
            Some(name) => format!("“{name}” opens at this picture."),
            None => "Then pick a slideshow.".into(),
        }));
        ui.add_space(8.0);
        if links.len() > 1 {
            ui.horizontal_wrapped(|ui| {
                ui.label(small("This computer's network"));
                egui::ComboBox::from_id_salt("phone-network").selected_text(&link.network).show_ui(ui, |ui| {
                    for (i, l) in links.iter().enumerate() {
                        if ui.selectable_label(i == self.at, &l.network).clicked() {
                            out.push(Cmd::Phone(Ask::Network(i)));
                        }
                    }
                });
            });
        }
        ui.add(egui::Label::new(RichText::new(&link.url).size(12.5).color(ACCENT)).wrap_mode(egui::TextWrapMode::Wrap));
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            if ui.button(if self.copied { "Link copied" } else { "Copy link" }).clicked() {
                out.push(Cmd::Phone(Ask::CopyLink));
            }
            if ui.button("Turn off").on_hover_text("Phones can no longer connect").clicked() {
                out.push(Cmd::Phone(Ask::TurnOff));
            }
        });
        ui.add_space(8.0);
        if connected {
            ui.label(RichText::new("Your phone is connected.").color(Color32::from_rgb(120, 210, 130)));
        } else if cfg!(windows) {
            ui.label(small("If Windows asks whether to allow this app on the network, choose Allow."));
        }
        ui.label(small(
            "Keep this window open while you watch. Anyone with this link can see and delete the files in your recent slideshows.",
        ));
    }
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
            panel: Some(Panel { playing: None, links: Ok(vec![]), at: 0, code: None, since: Instant::now(), paused, copied: false }),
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
        phone.show(None, None, std::sync::Arc::new(|| {}));
        assert!(phone.panel.as_ref().is_some_and(|p| p.links.is_err()));
        assert!(!phone.is_on());
    }
}
