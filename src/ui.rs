//! The window's drawing. One `draw` call per frame, from the worker's latest [`View`]; it returns
//! what the user asked for and never waits for the phone.

use std::hash::Hash;

use lune_ui::access::{Action, Node, Role, State, Value};
use lune_ui::color::{Rgba, mix, with_alpha};
use lune_ui::input::{FrameOutput, Keymap, NamedKey, RawInput};
use lune_ui::lunegit_dark::THEME;
use lune_ui::motion::{Cadence, MotionTier};
use lune_ui::paint::Rect;
use lune_ui::scene::Scene;
use lune_ui::shortcuts::Shortcuts;
use lune_ui::strings::{DisplayFormat, StringTable};
use lune_ui::text::{Spec, Style, TextSystem};
use lune_ui::ui::{FrameConfig, Sense, Ui, UiStore};

use crate::engine::Transfer;
use crate::worker::{Command, Phase, View};

/// The window's logical size.
pub const WINDOW: (f32, f32) = (560.0, 600.0);

const BG: Rgba = [13, 14, 16, 255];
const BLUE: Rgba = [0x4c, 0x8d, 0xff, 255];
const GREEN: Rgba = [0x3d, 0xd6, 0x8c, 255];
const AMBER: Rgba = [0xff, 0xb4, 0x4c, 255];
const ON_BLUE: Rgba = [0x08, 0x10, 0x1f, 255];
const DANGER_FILL: Rgba = [0x2a, 0x1d, 0x1d, 255];
const DANGER_LINE: Rgba = [0x5a, 0x2e, 0x2a, 255];
const DANGER_TEXT: Rgba = [0xff, 0xb4, 0xa8, 255];
const PAD: f32 = 24.0;
const CARD_RADIUS: f32 = 14.0;
const ROW_H: f32 = 56.0;

// ---- text helpers -----------------------------------------------------------------------------

/// Draws `text` at `(x, y)` and adds its accessibility node; returns its size.
fn put(ui: &mut Ui<'_>, key: impl Hash, at: (f32, f32), text: &str, st: Style) -> (f32, f32) {
    let id = ui.id(key);
    let (w, h) = ui.painter().text(&Spec::plain(text, st), at.0, at.1);
    let mut node = Node::new(id, Role::StaticText, text, Rect::new(at.0, at.1, w, h));
    node.value = Some(Value::Text(text.to_owned()));
    ui.node(node);
    (w, h)
}

fn measure(ui: &mut Ui<'_>, text: &str, st: Style) -> (f32, f32) {
    ui.painter().measure(&Spec::plain(text, st))
}

/// [`put`] cut with an ellipsis to `max_w`, vertically centred in a line of height `h` from `y`.
fn put_fit(
    ui: &mut Ui<'_>,
    key: impl Hash,
    at: (f32, f32),
    max_w: f32,
    text: &str,
    st: Style,
) -> (f32, f32) {
    let id = ui.id(key);
    let spec = ui.painter().elide(&Spec::plain(text, st), max_w.max(0.0));
    let (w, h) = ui.painter().text(&spec, at.0, at.1);
    let mut node = Node::new(id, Role::StaticText, text, Rect::new(at.0, at.1, w, h));
    node.value = Some(Value::Text(text.to_owned()));
    ui.node(node);
    (w, h)
}

/// Greedy word wrap of `text` into lines no wider than `max_w`.
fn wrap(ui: &mut Ui<'_>, text: &str, st: Style, max_w: f32) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let tried = if line.is_empty() {
            word.to_owned()
        } else {
            format!("{line} {word}")
        };
        if line.is_empty() || measure(ui, &tried, st).0 <= max_w {
            line = tried;
        } else {
            lines.push(std::mem::take(&mut line));
            line = word.to_owned();
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

fn card(ui: &mut Ui<'_>, rect: Rect) {
    let t = *ui.theme();
    ui.painter().fill(rect, CARD_RADIUS, t.surface_overlay);
    ui.painter()
        .ring(rect, CARD_RADIUS, 1.0, t.border_subtle, false);
}

// ---- buttons ----------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ButtonTone {
    Primary,
    Quiet,
}

/// A 10-px-radius action button. Returns whether it was activated (pointer, Enter or Space).
fn action_button(
    ui: &mut Ui<'_>,
    key: impl Hash,
    rect: Rect,
    text: &str,
    tone: ButtonTone,
    enabled: bool,
) -> bool {
    let id = ui.id(("button", key));
    let t = *ui.theme();
    let (mut clicked, hovered, pressed, focus_visible, live) = ui.with_enabled(enabled, |ui| {
        let r = ui.interact(id, rect, Sense::CLICK_FOCUS);
        let mut clicked = r.clicked;
        if r.enabled && (ui.consume_key(id, NamedKey::Enter) || ui.consume_key(id, NamedKey::Space))
        {
            clicked = true;
        }
        (clicked, r.hovered, r.pressed, r.focus_visible, r.enabled)
    });
    if !live {
        clicked = false;
    }
    let (fill, line, label) = match tone {
        ButtonTone::Primary => {
            let base = if !live {
                with_alpha(BLUE, 0.35)
            } else if pressed {
                mix(BLUE, [0, 0, 0, 255], 0.2)
            } else if hovered {
                mix(BLUE, [255, 255, 255, 255], 0.12)
            } else {
                BLUE
            };
            (
                base,
                None,
                if live {
                    ON_BLUE
                } else {
                    with_alpha(ON_BLUE, 0.6)
                },
            )
        }
        ButtonTone::Quiet => {
            let base = if pressed {
                t.surface_input
            } else if hovered {
                t.surface_hover
            } else {
                t.surface_overlay
            };
            let label = if live { t.fg_bright } else { t.fg_tertiary };
            (base, Some(t.border_subtle), label)
        }
    };
    let radius = 10.0;
    let p = ui.painter();
    p.fill(rect, radius, fill);
    if let Some(line) = line {
        p.ring(rect, radius, 1.0, line, false);
    }
    p.text_centered(&Spec::plain(text, Style::ui(13.0, label).bold()), rect);
    if focus_visible {
        p.ring(
            rect.inset(-3.0, -3.0),
            radius + 3.0,
            1.0,
            t.fg_secondary,
            false,
        );
    }
    let mut node = Node::new(id, Role::Button, text, rect);
    if live {
        node.states.insert(State::Focusable);
        node.actions.insert(Action::Default);
    } else {
        node.states.insert(State::Disabled);
    }
    ui.node(node);
    clicked
}

// ---- the frame --------------------------------------------------------------------------------

/// What the window keeps between frames.
#[derive(Default)]
pub struct Shell {
    store: UiStore,
    strings: StringTable,
    shortcuts: Shortcuts,
}

impl Shell {
    pub fn frame(
        &mut self,
        view: &View,
        input: &RawInput,
        text: &mut dyn TextSystem,
        logical: (f32, f32),
        keymap: Keymap,
    ) -> (Scene, FrameOutput, Vec<Command>) {
        let config = FrameConfig {
            theme: THEME,
            tier: MotionTier::Full,
            busy_cadence: Cadence::BUSY,
            strings: &self.strings,
            arg_format: &DisplayFormat,
            keymap,
            shortcuts: &self.shortcuts,
        };
        let mut ui = Ui::begin(&mut self.store, input, config, text);
        let commands = draw(&mut ui, Rect::new(0.0, 0.0, logical.0, logical.1), view);
        let (scene, out) = ui.finish();
        (scene, out, commands)
    }
}

pub fn bytes(n: u64) -> String {
    let n = n as f64;
    for (unit, size) in [("GB", 1e9), ("MB", 1e6), ("KB", 1e3)] {
        if n >= size {
            return format!("{:.1} {unit}", n / size);
        }
    }
    format!("{n} bytes")
}

/// Wrapped text from `y`; returns the y below it.
fn paragraph(ui: &mut Ui<'_>, key: &str, x: f32, mut y: f32, w: f32, text: &str, st: Style) -> f32 {
    for (i, line) in wrap(ui, text, st, w).iter().enumerate() {
        put(ui, (key, i), (x, y), line, st);
        y += st.line;
    }
    y
}

fn bar(ui: &mut Ui<'_>, rect: Rect, part: f32, color: Rgba) {
    let track = ui.theme().surface_input;
    let r = rect.h / 2.0;
    ui.painter().fill(rect, r, track);
    let w = rect.w * part.clamp(0.0, 1.0);
    if w >= rect.h {
        ui.painter()
            .fill(Rect::new(rect.x, rect.y, w, rect.h), r, color);
    }
}

fn status(v: &View) -> (Rgba, &'static str, String) {
    let failed = v.transfers.iter().any(|t| t.error.is_some());
    match &v.phase {
        Phase::NoPhone => (
            AMBER,
            "No phone connected",
            "Plug it in with a USB cable that carries data.".into(),
        ),
        Phase::Locked => (
            AMBER,
            "Waiting for the phone",
            "Unlock it, tap the USB notification and choose \u{201c}File transfer\u{201d}.".into(),
        ),
        Phase::Blocked(why) => (DANGER_TEXT, "Cannot open the phone", why.clone()),
        Phase::Ready => (
            BLUE,
            "Not mounted",
            "It is safe to unplug the phone.".into(),
        ),
        Phase::Finishing(_) => (
            AMBER,
            "Finishing up",
            "Sending the last files. Keep the phone plugged in.".into(),
        ),
        Phase::Mounted(_) if failed => (
            DANGER_TEXT,
            "Some files were not sent",
            "They are safe on this Mac.".into(),
        ),
        Phase::Mounted(_) if !v.transfers.is_empty() => (
            AMBER,
            "Copying to the phone",
            "Keep it plugged in until this list is empty.".into(),
        ),
        Phase::Mounted(p) => (GREEN, "Mounted in Finder", p.display().to_string()),
    }
}

/// Draws the whole window into `area`.
pub fn draw(ui: &mut Ui<'_>, area: Rect, v: &View) -> Vec<Command> {
    let t = *ui.theme();
    ui.painter().fill(area, 0.0, BG);
    let mut commands = Vec::new();
    let (x, w) = (area.x + PAD, area.w - 2.0 * PAD);
    let (color, title, detail) = status(v);
    let mounted = matches!(v.phase, Phase::Mounted(_));

    // The phone.
    let known = !v.phone.is_empty() && v.phase != Phase::NoPhone;
    let small = Style::ui(12.0, t.fg_secondary);
    let lines = wrap(ui, &detail, small, w - 40.0).len() as f32;
    let space = known && v.capacity > 0;
    let h = 88.0 + lines * small.line + if space { 40.0 } else { 0.0 };
    let phone = Rect::new(x, area.y + PAD, w, h);
    card(ui, phone);
    let (cx, cw) = (phone.x + 20.0, phone.w - 40.0);
    let name = if known { v.phone.as_str() } else { "Andromac" };
    put_fit(
        ui,
        "phone",
        (cx, phone.y + 18.0),
        cw,
        name,
        Style::ui(20.0, t.fg_bright).bold(),
    );
    ui.painter()
        .fill(Rect::new(cx, phone.y + 55.0, 8.0, 8.0), 4.0, color);
    put(
        ui,
        "status",
        (cx + 16.0, phone.y + 49.0),
        title,
        Style::ui(14.0, t.fg_bright).medium(),
    );
    let y = paragraph(ui, "detail", cx, phone.y + 72.0, cw, &detail, small);
    if space {
        let used = v.capacity.saturating_sub(v.free);
        bar(
            ui,
            Rect::new(cx, y + 10.0, cw, 6.0),
            used as f32 / v.capacity as f32,
            BLUE,
        );
        let text = format!("{} free of {}", bytes(v.free), bytes(v.capacity));
        put(ui, "space", (cx, y + 22.0), &text, small);
    }

    // The buttons.
    let y = phone.bottom() + 14.0;
    let half = (w - 12.0) / 2.0;
    let (left, right) = (
        Rect::new(x, y, half, 40.0),
        Rect::new(x + half + 12.0, y, half, 40.0),
    );
    if action_button(
        ui,
        "open",
        left,
        "Open in Finder",
        ButtonTone::Primary,
        mounted,
    ) {
        commands.push(Command::Open);
    }
    if mounted || matches!(v.phase, Phase::Finishing(_)) {
        if action_button(ui, "unmount", right, "Unmount", ButtonTone::Quiet, mounted) {
            commands.push(Command::Unmount);
        }
    } else {
        let can = v.phase == Phase::Ready;
        if action_button(ui, "mount", right, "Mount", ButtonTone::Quiet, can) {
            commands.push(Command::Mount);
        }
    }
    let mut y = left.bottom() + 16.0;

    if let Some(n) = &v.notice {
        let st = Style::ui(12.0, DANGER_TEXT);
        let lines = wrap(ui, n, st, w - 28.0).len() as f32;
        let note = Rect::new(x, y, w, lines * st.line + 20.0);
        ui.painter().fill(note, 10.0, DANGER_FILL);
        ui.painter().ring(note, 10.0, 1.0, DANGER_LINE, false);
        paragraph(ui, "notice", x + 14.0, y + 10.0, w - 28.0, n, st);
        y = note.bottom() + 16.0;
    }

    // What still has to reach the phone.
    let head = match v.transfers.len() {
        0 if mounted => "Everything is on the phone".to_owned(),
        0 => return commands,
        1 => "1 file to send".to_owned(),
        n => format!("{n} files to send"),
    };
    put(
        ui,
        "transfers",
        (x, y),
        &head,
        Style::ui(12.0, t.fg_tertiary),
    );
    y += 24.0;
    let room = ((area.bottom() - PAD - y) / (ROW_H + 8.0)).max(0.0) as usize;
    // Failures first: they need the user.
    let failed = v.transfers.iter().filter(|t| t.error.is_some());
    let going = v.transfers.iter().filter(|t| t.error.is_none());
    for tr in failed.chain(going).take(room) {
        row(ui, Rect::new(x, y, w, ROW_H), tr, &mut commands);
        y += ROW_H + 8.0;
    }
    commands
}

fn row(ui: &mut Ui<'_>, rect: Rect, tr: &Transfer, commands: &mut Vec<Command>) {
    let t = *ui.theme();
    card(ui, rect);
    let (x, w) = (rect.x + 14.0, rect.w - 28.0);
    let buttons = if tr.error.is_some() { 170.0 } else { 0.0 };
    let name = Style::ui(13.0, t.fg_bright);
    put_fit(
        ui,
        ("name", tr.ino),
        (x, rect.y + 9.0),
        w - buttons,
        &tr.name,
        name,
    );
    if let Some(e) = &tr.error {
        let st = Style::ui(11.0, DANGER_TEXT);
        put_fit(
            ui,
            ("error", tr.ino),
            (x, rect.y + 31.0),
            w - buttons,
            e,
            st,
        );
        let b = |dx: f32, bw: f32| Rect::new(rect.right() - dx, rect.y + 13.0, bw, 30.0);
        if action_button(
            ui,
            ("save", tr.ino),
            b(166.0, 90.0),
            "Save a copy",
            ButtonTone::Quiet,
            true,
        ) {
            commands.push(Command::Save(tr.ino));
        }
        if action_button(
            ui,
            ("retry", tr.ino),
            b(70.0, 58.0),
            "Retry",
            ButtonTone::Primary,
            true,
        ) {
            commands.push(Command::Retry(tr.ino));
        }
        return;
    }
    let part = if tr.size == 0 {
        0.0
    } else {
        tr.sent as f32 / tr.size as f32
    };
    bar(ui, Rect::new(x, rect.y + 38.0, w - 150.0, 5.0), part, BLUE);
    let text = if tr.sent == 0 {
        format!("Waiting, {}", bytes(tr.size))
    } else {
        format!("{} of {}", bytes(tr.sent), bytes(tr.size))
    };
    let st = Style::ui(11.0, t.fg_secondary);
    put_fit(
        ui,
        ("size", tr.ino),
        (x + w - 138.0, rect.y + 32.0),
        138.0,
        &text,
        st,
    );
}
