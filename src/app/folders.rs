//! "Folders": the panel that shows what the slideshow on screen is made of,
//! and adds and removes folders.

use std::path::PathBuf;
use std::time::Instant;

use egui::{Align, Color32, Layout, RichText, Sense, vec2};

use super::Cmd;
use super::chrome::{Icon, icon_atom, icon_button_enabled, paint_icon};
use super::panel::{self, RED, small, text};
use super::picker::reveal;
use super::viewer::Viewer;
use crate::roots::{Roots, name_of};

/// What the menu and the panel's buttons ask for.
#[derive(Clone, Debug, PartialEq)]
pub enum Ask {
    Show,
    Close,
    /// Pick folders to add.
    Pick,
    /// Add these to the slideshow of the folders `to`, which they were
    /// picked for.
    Add {
        to: Roots,
        folders: Vec<PathBuf>,
    },
    Remove(PathBuf),
}

/// The panel, while it is open.
pub struct Panel {
    /// When it opened.
    pub since: Instant,
    /// Opening it paused the slideshow.
    pub paused: bool,
    /// What came of the last thing asked for.
    pub note: Option<String>,
}

impl Panel {
    pub fn new(paused: bool) -> Panel {
        Panel { since: Instant::now(), paused, note: None }
    }

    pub fn ui(&self, ctx: &egui::Context, v: &Viewer, out: &mut Vec<Cmd>) {
        let folders = &v.session.source;
        let close = panel::show(ctx, "Folders", self.since, 480.0, |ui, _| {
            for folder in folders.iter() {
                let missing = v.src.coll.stats.missing.iter().find(|m| m.path == *folder);
                ui.push_id(folder, |ui| {
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let tip =
                                if folders.len() > 1 { "Leave out of this slideshow. No file is deleted." } else { "The only folder" };
                            if icon_button_enabled(ui, Icon::Remove, tip, folders.len() > 1) {
                                out.push(Cmd::Folders(Ask::Remove(folder.clone())));
                            }
                            if let Some(m) = missing {
                                ui.label(RichText::new(if m.found { "Can't be read" } else { "Not found" }).size(12.0).color(RED));
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                let grey = if missing.is_some() { 120 } else { 200 };
                                let (at, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
                                paint_icon(ui.painter(), Icon::Folder, at.center(), Color32::from_gray(grey));
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 1.0;
                                    ui.add(egui::Label::new(text(&name_of(folder))).truncate());
                                    ui.add(egui::Label::new(small(&folder.display().to_string())).truncate());
                                });
                            });
                        });
                    });
                });
                ui.add_space(4.0);
            }
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let add = egui::Button::new((icon_atom(Icon::Folder), RichText::new("Add folders…"))).min_size(vec2(0.0, 30.0));
                if reveal(ui.add(add)).clicked() {
                    out.push(Cmd::Folders(Ask::Pick));
                }
                ui.label(small("or drop them on this window"));
            });
            if let Some(note) = &self.note {
                ui.label(RichText::new(note).size(12.0).color(RED));
            }
            ui.add_space(8.0);
            let mut on = v.session.recursive;
            if reveal(ui.checkbox(&mut on, "Include subfolders")).changed() {
                out.push(Cmd::Subfolders(on));
            }
        });
        if close {
            out.push(Cmd::Folders(Ask::Close));
        }
    }
}
