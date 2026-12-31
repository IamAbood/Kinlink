//! The "Screens" look: black, with the last picture of each PC as its card, and a thin bar of
//! controls during a session.
use crate::crypto::Pub;
use crate::i18n::tr;
use crate::signal::Friend;
use crate::theme::{self as t, Icon};
use egui::{Color32, FontId, Painter, Rect, Sense, Stroke, Ui, pos2, vec2};
use std::collections::HashMap;
use std::path::PathBuf;

pub const PANEL: Color32 = Color32::from_rgb(0x1C, 0x1C, 0x20);
pub const BUTTON: Color32 = Color32::from_rgb(0x2C, 0x2C, 0x32);
pub const GREY: Color32 = Color32::from_rgb(0xBD, 0xBD, 0xC4);
const LEAVE: Color32 = Color32::from_rgb(0xFF, 0xB3, 0xC1);

pub fn panel() -> egui::Frame {
    egui::Frame::NONE.fill(PANEL).corner_radius(18.0).inner_margin(egui::Margin::same(16))
}

// ---------------------------------------------------------------- kept pictures

/// The last picture of each PC (Settings can turn this off).
pub struct Shots {
    on: bool,
    tex: HashMap<Pub, Option<egui::TextureHandle>>,
}

/// Android never backs this folder up to the cloud.
fn dir() -> Option<PathBuf> {
    Some(crate::settings::data_dir()?.parent()?.join("no_backup").join("screens"))
}

fn off_file() -> Option<PathBuf> {
    Some(crate::settings::data_dir()?.join("no-screens"))
}

fn file_name(p: &Pub) -> String {
    p.iter().map(|b| format!("{b:02x}")).collect::<String>() + ".rgb"
}

impl Shots {
    pub fn new() -> Self {
        Self { on: !off_file().is_some_and(|f| f.exists()), tex: HashMap::new() }
    }

    pub fn on(&self) -> bool {
        self.on
    }

    /// Turning it off deletes the pictures.
    pub fn set_on(&mut self, on: bool) {
        self.on = on;
        self.reload();
        if on {
            let _ = off_file().map(std::fs::remove_file);
        } else {
            let _ = off_file().map(|f| std::fs::write(f, ""));
            let _ = dir().map(std::fs::remove_dir_all);
        }
    }

    /// Read them again when they're next shown (textures are lost with the window).
    pub fn reload(&mut self) {
        self.tex.clear();
    }

    pub fn keep(&mut self, who: &Pub, f: &crate::codec::Frame) {
        if !self.on {
            return;
        }
        let (Some(d), Some((w, h, rgb))) = (dir(), crate::shots::thumb(f.w, f.h, &f.y, &f.u, &f.v)) else { return };
        if let Err(e) = crate::shots::save(&d.join(file_name(who)), w, h, &rgb) {
            crate::plog!("couldn't keep the screen's picture: {e}");
        }
        self.tex.remove(who);
    }

    /// Deletes pictures of PCs that aren't friends anymore.
    pub fn prune(&self, friends: &[(Friend, bool)]) {
        let Some(Ok(files)) = dir().map(std::fs::read_dir) else { return };
        for f in files.flatten() {
            if !friends.iter().any(|(p, _)| f.file_name().to_str() == Some(&file_name(&p.public))) {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }

    fn get(&mut self, ctx: &egui::Context, who: &Pub) -> Option<&egui::TextureHandle> {
        if !self.on {
            return None;
        }
        self.tex
            .entry(*who)
            .or_insert_with(|| {
                let (w, h, rgb) = crate::shots::load(&dir()?.join(file_name(who)))?;
                Some(ctx.load_texture("screen", egui::ColorImage::from_rgb([w, h], &rgb), egui::TextureOptions::LINEAR))
            })
            .as_ref()
    }
}

// ---------------------------------------------------------------- home

/// One PC: its last picture, name and state. True = tapped while it can be connected to.
pub fn card(ui: &mut Ui, shots: &mut Shots, f: &Friend, online: bool, ready: bool, w: f32) -> bool {
    let pic_h = (w * 9.0 / 16.0 * if online { 1.0 } else { 0.55 }).round();
    let (all, _) = ui.allocate_exact_size(vec2(w, pic_h + 36.0), Sense::hover());
    if !ui.is_rect_visible(all) {
        return false;
    }
    let r = Rect::from_min_size(all.min, vec2(w, pic_h));
    ui.painter().rect_filled(r, 18.0, PANEL);
    if let Some(tex) = shots.get(ui.ctx(), &f.public) {
        // Fill the card: cut what doesn't fit (both sides alike, but keep the top of the screen).
        let (pic, want) = (tex.aspect_ratio(), r.aspect_ratio());
        let uv = if pic > want {
            let k = want / pic;
            Rect::from_min_max(pos2((1.0 - k) / 2.0, 0.0), pos2((1.0 + k) / 2.0, 1.0))
        } else {
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, pic / want))
        };
        egui::Image::new(tex).uv(uv).corner_radius(18.0).tint(Color32::from_gray(if online { 255 } else { 95 })).paint_at(ui, r);
    } else {
        // Nothing seen yet: their profile picture instead.
        let mut in_card = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_center_size(r.center(), vec2(56.0, 56.0))));
        in_card.set_clip_rect(r.intersect(ui.clip_rect()));
        t::avatar_pic(&mut in_card, &f.display(), f.pic, Some(false).filter(|_| !online), 56.0);
    }
    // After the profile picture, which would take taps in the middle otherwise.
    let resp = ui.interact(all, egui::Id::new(("card", f.public)), if online && ready { Sense::click() } else { Sense::hover() });
    let p = ui.painter();
    if resp.is_pointer_button_down_on() {
        p.rect_filled(r, 18.0, Color32::from_black_alpha(90));
    }
    if online {
        let c = r.max - vec2(32.0, 32.0);
        p.circle_filled(c, 20.0, Color32::WHITE);
        t::icon(p, Rect::from_center_size(c + vec2(-0.5, 0.0), vec2(17.0, 17.0)), Icon::Play, Color32::BLACK);
    }
    // "name#tag" in full: two PCs can have the same name.
    let y = r.max.y + 21.0;
    let state = p.layout_no_wrap(tr(if online { "Online" } else { "Offline" }), FontId::proportional(14.0), GREY);
    let sx = all.max.x - 4.0 - state.size().x;
    p.circle_filled(pos2(sx - 12.0, y), 4.0, if online { t::MINT() } else { Color32::from_gray(0x77) });
    p.galley(pos2(sx, y - state.size().y / 2.0), state, GREY);
    let mut job = egui::text::LayoutJob::simple_singleline(crate::rtl::show(&f.display()), FontId::new(18.0, t::bold()), Color32::WHITE);
    job.wrap = egui::text::TextWrapping::truncate_at_width(sx - 28.0 - all.min.x);
    let name = p.layout_job(job);
    p.galley(pos2(all.min.x + 4.0, y - name.size().y / 2.0), name, Color32::WHITE);
    resp.clicked()
}

/// Round button in the bottom bar.
pub fn round(ui: &mut Ui, icon: Icon, on: bool) -> bool {
    let (r, resp) = ui.allocate_exact_size(vec2(50.0, 50.0), Sense::click());
    let (bg, fg) = if on || resp.is_pointer_button_down_on() { (Color32::WHITE, Color32::BLACK) } else { (BUTTON, Color32::WHITE) };
    ui.painter().circle_filled(r.center(), 25.0, bg);
    t::icon(ui.painter(), Rect::from_center_size(r.center(), vec2(20.0, 20.0)), icon, fg);
    resp.clicked()
}

// ---------------------------------------------------------------- session bar

#[derive(Clone, Copy, PartialEq)]
pub enum Bar {
    Show,
    Hide,
    Keyboard,
    Monitor,
    Sound,
    Mic,
    Pad,
    More,
    Leave,
}

pub struct BarState {
    /// Sideways: the bar runs down the right edge, else across the top.
    pub wide: bool,
    pub open: bool,
    pub keyboard: bool,
    pub sound: bool,
    pub mic: bool,
    pub pad: bool,
    /// The PC has more than one monitor: which one is shown ("" = all of them).
    pub monitor: Option<String>,
}

/// The thin bar during a session. Returns what was tapped.
pub fn bar(ctx: &egui::Context, s: &BarState) -> Option<Bar> {
    let mut items = Vec::new();
    if s.open {
        items.push((Bar::Hide, false));
        if !s.pad {
            items.push((Bar::Keyboard, s.keyboard));
        }
        if s.monitor.is_some() {
            items.push((Bar::Monitor, false));
        }
        items.extend([(Bar::Sound, s.sound), (Bar::Mic, s.mic), (Bar::Pad, s.pad), (Bar::More, false), (Bar::Leave, false)]);
    } else {
        items.push((Bar::Show, false));
    }
    let n = items.len() as f32;
    let screen = ctx.content_rect();
    // Every button fits on small phones too.
    let len = (((if s.wide { screen.height() } else { screen.width() }) - 24.0) / n).min(50.0).floor();
    let size = if s.wide { vec2(50.0, len * n) } else { vec2(len * n, 50.0) };
    let (align, off) = if s.wide { (egui::Align2::RIGHT_CENTER, [-8.0, 0.0]) } else { (egui::Align2::CENTER_TOP, [0.0, 40.0]) };
    let mut hit = None;
    egui::Area::new(egui::Id::new("bar")).anchor(align, off).show(ctx, |ui| {
        let (all, _) = ui.allocate_exact_size(size + vec2(6.0, 6.0), Sense::hover());
        ui.painter().rect(all, 28.0, Color32::from_black_alpha(215), Stroke::new(1.0, BUTTON), egui::StrokeKind::Inside);
        for (i, (what, on)) in items.into_iter().enumerate() {
            let step = i as f32 * len;
            let at = all.min + vec2(3.0, 3.0) + if s.wide { vec2(0.0, step) } else { vec2(step, 0.0) };
            let r = Rect::from_min_size(at, if s.wide { vec2(50.0, len) } else { vec2(len, 50.0) });
            let resp = ui.interact(r, egui::Id::new(("bar", i)), Sense::click());
            let p = ui.painter();
            let bg = if what == Bar::Leave { Some(LEAVE) } else if on { Some(Color32::WHITE) } else { resp.is_pointer_button_down_on().then_some(BUTTON) };
            if let Some(bg) = bg {
                p.circle_filled(r.center(), len.min(50.0) / 2.0 - 1.0, bg);
            }
            let fg = if what == Bar::Leave { Color32::from_rgb(0x4A, 0x07, 0x17) } else if on { Color32::BLACK } else { Color32::WHITE };
            draw(p, Rect::from_center_size(r.center(), vec2(22.0, 22.0)), what, on, s, fg);
            if resp.clicked() {
                hit = Some(what);
            }
        }
    });
    hit
}

fn draw(p: &Painter, r: Rect, what: Bar, on: bool, s: &BarState, c: Color32) {
    let k = r.width() / 24.0;
    let at = |x: f32, y: f32| r.min + vec2(x * k, y * k);
    let st = Stroke::new(1.9 * k, c);
    let icon = match what {
        Bar::Show | Bar::Hide => {
            // Points at the edge the bar goes to, or comes from.
            let d = if what == Bar::Hide { 3.5 } else { -3.5 };
            let pts = if s.wide { [at(12.0 - d, 5.0), at(12.0 + d, 12.0), at(12.0 - d, 19.0)] } else { [at(5.0, 12.0 + d), at(12.0, 12.0 - d), at(19.0, 12.0 + d)] };
            p.add(egui::Shape::line(pts.to_vec(), st));
            return;
        }
        Bar::Leave => {
            let pts = (0..=20).map(|i| (-50.0 + 280.0 * i as f32 / 20.0f32).to_radians()).map(|a| at(12.0 + 8.0 * a.cos(), 13.0 + 8.0 * a.sin())).collect();
            p.add(egui::Shape::line(pts, st));
            p.line_segment([at(12.0, 3.0), at(12.0, 12.0)], st);
            return;
        }
        Bar::Keyboard => Icon::Keyboard,
        Bar::Monitor => Icon::Monitor,
        Bar::Sound => Icon::Sound,
        Bar::Mic => Icon::Mic,
        Bar::Pad => Icon::Gamepad,
        Bar::More => Icon::More,
    };
    t::icon(p, r, icon, c);
    if let (Bar::Monitor, Some(n)) = (what, &s.monitor) {
        p.text(at(12.0, 10.0), egui::Align2::CENTER_CENTER, n, FontId::new(10.0, t::bold()), c);
    }
    if matches!(what, Bar::Sound | Bar::Mic) && !on {
        p.line_segment([at(3.0, 3.0), at(21.0, 21.0)], Stroke::new(4.5 * k, Color32::BLACK));
        p.line_segment([at(3.0, 3.0), at(21.0, 21.0)], st);
    }
}
