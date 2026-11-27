//! Watching the open document for changes made by other programs.
//!
//! desigma reads a file once when it opens it. Without this module a file rewritten on disk
//! (by a code generator, a sync client, or a second editor) stays invisible until the user
//! reopens it — and a stray Cmd-S in the editor silently overwrites the newer file.
//!
//! We poll the file's stamp (mtime + size) once a second, which is cheap and works on every
//! platform without extra dependencies:
//! * no unsaved edits -> reload silently and say so in a toast;
//! * unsaved edits -> ask: Reload (throw mine away) / Keep mine (stop watching this
//!   version) / Keep both (write mine to a "(my copy)" file, then take the newer one).

use crate::app::App;
use egui::{Align2, Context, Id, Order, Pos2, Rect, Vec2};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// Identity of a file version: modification time plus length (both change on a rewrite).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stamp {
    mtime: Option<SystemTime>,
    len: u64,
}

pub fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(Stamp { mtime: meta.modified().ok(), len: meta.len() })
}

/// The file we are watching, the version we last read or wrote, and whether the user has been
/// asked about a change and not answered yet.
pub struct Watch {
    pub path: PathBuf,
    pub seen: Stamp,
    pub next_check: Instant,
    pub asked: bool,
}

impl Watch {
    fn at(path: &Path) -> Option<Self> {
        let seen = stamp(path)?;
        Some(Self { path: path.to_path_buf(), seen, next_check: Instant::now(), asked: false })
    }
}

impl App {
    /// Start watching `path` as of its current contents (after opening, saving, or reloading).
    pub fn watch_external(&mut self, path: &Path) {
        // Only real files on disk can change underneath us; library files autosave instead.
        self.ext_watch = if self.lib_file.is_none() { Watch::at(path) } else { None };
    }

    pub fn stop_watching(&mut self) {
        self.ext_watch = None;
    }

    /// Called once per frame. Cheap: the stamp is only read once a second.
    pub fn poll_external_change(&mut self, ctx: &Context) {
        // While a live collaboration session is active, swapping the document on the host
        // would yank it out from under connected peers, and guests must never replace their
        // buffer from an external file. Skip watching entirely while connected.
        if self.collab.active() {
            return;
        }
        let Some(w) = self.ext_watch.as_ref() else { return };
        if w.asked || Instant::now() < w.next_check {
            return;
        }
        let path = w.path.clone();
        let seen = w.seen;
        if let Some(w) = self.ext_watch.as_mut() {
            w.next_check = Instant::now() + Duration::from_millis(1000);
        }
        let Some(now) = stamp(&path) else { return };
        if now == seen {
            return;
        }
        // A sync client rewriting the time of our own save is not a change; with unsaved
        // edits it would otherwise ask about a file nobody else touched.
        let dirty = self.edits_unsaved() && !self.disk_matches_saved(&path);
        if let Some(w) = self.ext_watch.as_mut() {
            // Remember the version we just saw so a dismissed prompt does not come back every second.
            w.seen = now;
            w.asked = dirty;
        }
        if dirty {
            ctx.request_repaint();
        } else {
            self.reload_watched();
        }
    }

    /// Whether the file on disk holds exactly the version we last opened or saved.
    fn disk_matches_saved(&self, path: &Path) -> bool {
        self.file_hash.is_some_and(|h| crate::io::load_path_noted(path).is_ok_and(|(doc, _)| crate::home::session::doc_hash(&doc) == h))
    }

    /// Reload the watched file from disk, keeping the user's viewport where it was.
    pub fn reload_watched(&mut self) {
        let Some(w) = self.ext_watch.as_ref() else { return };
        let path = w.path.clone();
        let view = self.view;
        match crate::io::load_path_noted(&path) {
            Ok((doc, _notes)) => {
                // Cloud-synced folders (iCloud/Dropbox/OneDrive) often rewrite mtime shortly
                // after our own save. If the file on disk hashes identical to our current
                // document, the reload is a no-op that would pointlessly wipe selection and
                // undo history. Skip it.
                let disk_hash = crate::home::session::doc_hash(&doc);
                if self.file_hash == Some(disk_hash) {
                    self.watch_external(&path);
                    return;
                }
                self.replace_document(doc, Some(path.clone()));
                self.view = view;
                self.show_toast(format!("Reloaded {} (changed on disk)", path.display()), false);
            }
            Err(e) => self.show_toast(e, true),
        }
        self.watch_external(&path);
    }

    /// Write the in-memory document beside the file as "<name> (my copy).desigma", then take the
    /// version on disk. The one answer that cannot lose anything.
    pub fn save_copy_and_reload(&mut self) {
        let Some(w) = self.ext_watch.as_ref() else { return };
        let path = w.path.clone();
        if let Some(w) = self.ext_watch.as_mut() {
            w.asked = false;
        }
        let copy = unique_copy_path(&path);
        match crate::io::save_path(&self.doc, &copy) {
            Ok(saved) => {
                self.show_toast(format!("Saved your edits to {}", saved.display()), false);
                self.reload_watched();
            }
            Err(e) => self.show_toast(e, true),
        }
    }

    /// Keep the in-memory document; stop treating the on-disk version as news.
    pub fn keep_local_changes(&mut self) {
        if let Some(w) = self.ext_watch.as_mut() {
            w.asked = false;
            w.next_check = Instant::now() + Duration::from_millis(1000);
        }
    }
}

/// `<dir>/<stem> (my copy).<ext>`, adding a number if that name is taken.
fn unique_copy_path(path: &Path) -> PathBuf {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "copy".into());
    let ext = path.extension().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "desigma".into());
    let mut n = 1;
    loop {
        let name = if n == 1 { format!("{stem} (my copy).{ext}") } else { format!("{stem} (my copy {n}).{ext}") };
        let candidate = dir.join(name);
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// The "this file changed on disk" question, shown as a card in the bottom-right corner
/// (the same place desktop apps put non-blocking notices) so it does not cover the canvas.
pub fn dialog(app: &mut App, ctx: &Context) {
    let Some(w) = app.ext_watch.as_ref() else { return };
    if !w.asked {
        return;
    }
    let path = w.path.clone();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let screen = ctx.content_rect();
    const W: f32 = 400.0;
    const PAD: f32 = 16.0;
    const BTN: f32 = 32.0;
    let body = crate::i18n::tr("Another program changed this file on disk. You have unsaved edits.");
    let r = Rect::from_min_size(Pos2::new(screen.right() - W - 20.0, screen.bottom() - 20.0 - 206.0), Vec2::new(W, 206.0));
    let mut answer: Option<Answer> = None;
    egui::Area::new(Id::new("external-change")).order(Order::Foreground).fixed_pos(r.min).interactable(true).show(ctx, |ui| {
        let p = ui.painter().clone();
        crate::widgets::elevation_shadow(&p, r, crate::theme::MENU_RADIUS);
        crate::widgets::menu_panel(&p, r, crate::theme::MENU_RADIUS);
        let x0 = r.left() + PAD;
        let y = r.top() + PAD;
        p.text(Pos2::new(x0, y + 8.0), Align2::LEFT_CENTER, crate::i18n::tr("File changed on disk"), crate::theme::font_body_strong(), crate::theme::TEXT);
        let g = p.layout(body.to_string(), crate::theme::font_small(), crate::theme::TEXT_SECONDARY, W - PAD * 2.0);
        p.galley(Pos2::new(x0, y + 30.0), g, crate::theme::TEXT_SECONDARY);
        let g = p.layout(name, crate::theme::font_small(), crate::theme::TEXT_TERTIARY, W - PAD * 2.0);
        p.galley(Pos2::new(x0, y + 74.0), g, crate::theme::TEXT_TERTIARY);

        // Bottom row: the answer that cannot lose anything.
        let primary = Rect::from_min_size(Pos2::new(x0, r.bottom() - PAD - BTN), Vec2::new(W - PAD * 2.0, BTN));
        if crate::comments::ui::button(ui, primary, "ext-both", "Keep both (save a copy)", true, true).clicked() {
            answer = Some(Answer::Both);
        }
        crate::widgets::record(ui, "ext-both", primary);

        // Row above: the two destructive/plain answers, right aligned.
        let by = primary.top() - 8.0 - BTN;
        let mut right = r.right() - PAD;
        for (id, text, a) in [("ext-keep", "Keep my changes", Answer::Keep), ("ext-reload", "Reload", Answer::Reload)] {
            let label = crate::i18n::tr(text);
            let w = crate::comments::ui::button_width(&p, label) + 16.0;
            let br = Rect::from_min_size(Pos2::new(right - w, by), Vec2::new(w, BTN));
            if crate::comments::ui::button(ui, br, id, label, false, true).clicked() {
                answer = Some(a);
            }
            crate::widgets::record(ui, id, br);
            right = br.left() - 8.0;
        }
    });
    match answer {
        Some(Answer::Reload) => app.reload_watched(),
        Some(Answer::Keep) => app.keep_local_changes(),
        Some(Answer::Both) => app.save_copy_and_reload(),
        None => {}
    }
}

enum Answer {
    Reload,
    Keep,
    Both,
}

#[derive(serde::Deserialize)]
struct AgentLock {
    #[allow(dead_code)]
    path: String,
    pid: u32,
    #[allow(dead_code)]
    started_at: u64,
    heartbeat_at: u64,
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub(crate) fn agent_lock_path(design_path: &Path) -> PathBuf {
    let canon = std::fs::canonicalize(design_path).unwrap_or_else(|_| design_path.to_path_buf());
    let hash = fnv1a64(canon.to_string_lossy().as_bytes());
    std::env::temp_dir().join("desigma-agent-locks").join(format!("{hash:016x}.json"))
}

fn is_agent_lock_alive(lock_path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(lock_path) else { return false };
    let Ok(lock) = serde_json::from_slice::<AgentLock>(&bytes) else { return false };
    let now = SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    if now.saturating_sub(lock.heartbeat_at) > 30 {
        return false;
    }
    #[cfg(target_os = "linux")]
    if !Path::new(&format!("/proc/{}", lock.pid)).exists() {
        return false;
    }
    true
}

impl App {
    /// Polls the external agent lockfile (~250ms) and immediately triggers `poll_external_change`
    /// when the lock transitions from active to released.
    pub fn poll_agent_lock(&mut self, ctx: &Context) {
        if self.collab.active() || self.home.is_some() || self.lib_file.is_some() {
            self.agent_lock_active = false;
            return;
        }
        let Some(path) = self.file_path.clone() else {
            self.agent_lock_active = false;
            return;
        };
        let now = Instant::now();
        if self.agent_lock_next_check.is_some_and(|t| now < t) {
            if self.agent_lock_active && !self.agent_lock_dismissed {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
            return;
        }
        self.agent_lock_next_check = Some(now + Duration::from_millis(250));
        let locked = is_agent_lock_alive(&agent_lock_path(&path));
        let was_locked = self.agent_lock_active;
        self.agent_lock_active = locked;
        if !locked {
            self.agent_lock_dismissed = false;
            if was_locked {
                if let Some(w) = self.ext_watch.as_mut() {
                    w.next_check = now;
                }
                self.poll_external_change(ctx);
            }
        } else {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

/// Foreground modal overlay blocking canvas/panel interaction while an external agent holds the lock.
pub fn agent_lock_overlay(app: &mut App, ctx: &Context) {
    if !app.agent_lock_active || app.agent_lock_dismissed || app.collab.active() || app.home.is_some() {
        return;
    }
    let screen = ctx.content_rect();
    const W: f32 = 340.0;
    const H: f32 = 104.0;
    const PAD: f32 = 20.0;
    const BTN: f32 = 28.0;
    let rect = Rect::from_center_size(screen.center() - Vec2::new(0.0, 24.0), Vec2::new(W, H));
    egui::Area::new(Id::new("agent-lock-overlay"))
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            ui.allocate_rect(screen, egui::Sense::click_and_drag());
            let p = ui.painter().clone();
            p.rect_filled(screen, 0.0, egui::Color32::from_black_alpha(120));
            crate::widgets::elevation_shadow(&p, rect, crate::theme::MENU_RADIUS);
            crate::widgets::menu_panel(&p, rect, crate::theme::MENU_RADIUS);
            let msg = crate::i18n::tr("Agent is editing this design...");
            p.text(
                Pos2::new(rect.left() + PAD, rect.top() + PAD + 10.0),
                Align2::LEFT_CENTER,
                msg,
                crate::theme::font_body_strong(),
                crate::theme::TEXT,
            );
            let label = crate::i18n::tr("Unlock");
            let bw = crate::comments::ui::button_width(&p, label) + 16.0;
            let br = Rect::from_min_size(Pos2::new(rect.right() - PAD - bw, rect.bottom() - PAD - BTN), Vec2::new(bw, BTN));
            if crate::comments::ui::button(ui, br, "agent-lock-unlock", label, false, true).clicked() {
                app.agent_lock_dismissed = true;
            }
            crate::widgets::record(ui, "agent-lock-unlock", br);
        });
}
