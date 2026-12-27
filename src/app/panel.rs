//! A panel in front of the window, as "Play on phone" and "Folders" are.

use std::time::Instant;

use egui::{Align, Color32, CornerRadius, Layout, RichText, Vec2, vec2};

use super::chrome::{Icon, icon_button};

pub const RED: Color32 = Color32::from_rgb(240, 120, 110);

/// Show the panel opened at `since`, up to `widest` across, with `body` in
/// the room given to it.  Whether the user closed it, by its button or by a
/// click beside it.
pub fn show(ctx: &egui::Context, title: &str, since: Instant, widest: f32, body: impl FnOnce(&mut egui::Ui, Vec2)) -> bool {
    let screen = ctx.content_rect().size();
    let margin = if screen.x < 480.0 || screen.y < 400.0 { 12.0 } else { 22.0 };
    let width = (screen.x - 2.0 * margin - 16.0).min(widest);
    let frame = egui::Frame::new()
        .fill(Color32::from_gray(30))
        .stroke(egui::Stroke::new(1.0, Color32::from_gray(60)))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(margin);
    let mut close = false;
    // An id of its own each time: no button keeps the focus from the last.
    let modal =
        egui::Modal::new(egui::Id::unique((title, since))).frame(frame).backdrop_color(Color32::from_black_alpha(170)).show(ctx, |ui| {
            ui.set_width(width);
            // Room to grow into: a row more needs no new size.
            ui.set_max_height(screen.y - 2.0 * margin - 16.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).size(18.0).color(Color32::from_gray(240)));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    close = icon_button(ui, Icon::Close, "Close (Esc)").clicked();
                });
            });
            // In a small window it scrolls.
            let room = ui.available_height();
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(10.0);
                body(ui, vec2(width, room));
            });
        });
    close || modal.backdrop_response.clicked()
}

pub fn text(s: &str) -> RichText {
    RichText::new(s).color(Color32::from_gray(225))
}

pub fn small(s: &str) -> RichText {
    RichText::new(s).size(12.0).color(Color32::from_gray(140))
}
