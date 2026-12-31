//! Draws the window offscreen in a few states: `cargo run --example dump -- <dir>`.

use std::path::PathBuf;
use std::time::Duration;

use andromac::engine::Transfer;
use andromac::fonts;
use andromac::ui::{Shell, WINDOW};
use andromac::worker::{Phase, View};
use lune_ui::dump;
use lune_ui::frame::FrameRenderer;
use lune_ui::gpu::{self, Gpu};
use lune_ui::input::{Keymap, Repaint};
use lune_ui::scene::FrameParams;
use lune_ui::testing::ScriptedInput;

fn main() -> Result<(), String> {
    let dir = PathBuf::from(std::env::args().nth(1).ok_or("usage: dump <dir>")?);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let base = View {
        phase: Phase::Mounted("/Volumes/Galaxy".into()),
        phone: "Galaxy".into(),
        capacity: 256_000_000_000,
        free: 91_000_000_000,
        ..View::default()
    };
    let file = |ino, name: &str, sent, error: Option<&str>| Transfer {
        ino,
        name: name.into(),
        size: 734_000_000,
        sent,
        error: error.map(Into::into),
    };
    let views = [
        ("nophone", View::default()),
        (
            "locked",
            View {
                phase: Phase::Locked,
                capacity: 0,
                ..base.clone()
            },
        ),
        ("mounted", base.clone()),
        (
            "sending",
            View {
                transfers: vec![
                    file(1, "Holiday 2026.mp4", 512_000_000, None),
                    file(2, "Presentation.pdf", 0, None),
                ],
                ..base.clone()
            },
        ),
        (
            "copying",
            View {
                transfers: vec![
                    file(
                        1,
                        "holiday video with a rather long file name for one row.mp4",
                        312_000_000,
                        None,
                    ),
                    file(2, "notes.pdf", 0, None),
                    file(3, "movie.mkv", 0, Some("storage full")),
                ],
                notice: Some(
                    "Some files could not be sent. Retry them or save a copy first.".into(),
                ),
                ..base
            },
        ),
    ];
    let mut gpu = pollster::block_on(Gpu::new(gpu::instance(None), None))?;
    let mut renderer = FrameRenderer::new(&mut gpu, wgpu::TextureFormat::Bgra8Unorm);
    let mut text = fonts::text_cache();
    for (name, view) in views {
        let size = (WINDOW.0 as u32 * 2, WINDOW.1 as u32 * 2);
        let mut shell = Shell::default();
        let mut input = ScriptedInput::new(WINDOW, 2.0);
        let mut scene = None;
        for n in 0..60 {
            input.set_time(Duration::from_millis(n * 16));
            let raw = input.end_frame();
            let (s, out, _) = shell.frame(&view, &raw, &mut text, WINDOW, Keymap::MAC);
            scene = Some(s);
            if n > 0 && out.repaint == Repaint::Idle {
                break;
            }
        }
        let scene = scene.ok_or("no frame")?;
        let target = dump::target(&gpu.device, renderer.format(), size);
        let tv = target.create_view(&Default::default());
        let params = FrameParams {
            size,
            scale: 2.0,
            ..FrameParams::default()
        };
        // The first draw fills the glyph atlas.
        for _ in 0..2 {
            renderer.draw(&mut gpu, &mut text, &scene, &tv, params)?;
            gpu.end_frame(&mut text);
        }
        let rgba = dump::read_rgba(&gpu.device, &gpu.queue, &target)?;
        dump::write_png(&dir.join(format!("{name}.png")), size, &rgba)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}
