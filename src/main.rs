//! The window loop. The phone is the `worker` thread's business; this one only draws its latest
//! view and passes on clicks.
#![forbid(unsafe_code)]

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::Instant;

use andromac::fonts;
use andromac::ui::{Shell, WINDOW};
use andromac::worker::{self, Command, Shared};
use lune_ui::frame::FrameRenderer;
use lune_ui::gpu::{self, Gpu};
use lune_ui::input::{OutputState, Translator, control_flow, keymap};
use lune_ui::scene::FrameParams;
use lune_ui::surface::{Acquired, SurfaceOptions, WindowSurface};
use lune_ui::text::TextCache;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::window::{Window, WindowId};

/// The window, its surface and everything that draws into it.
struct Shown {
    window: Arc<Window>,
    surface: WindowSurface,
    gpu: Gpu,
    text: TextCache,
    renderer: FrameRenderer,
    translator: Translator,
    output: OutputState,
}

struct App {
    view: Shared,
    commands: Sender<Command>,
    shell: Shell,
    shown: Option<Shown>,
    start: Instant,
    exit_code: u8,
}

impl App {
    fn open(event_loop: &ActiveEventLoop) -> Result<Shown, String> {
        let attrs = Window::default_attributes()
            .with_title("Andromac")
            .with_inner_size(LogicalSize::new(WINDOW.0, WINDOW.1))
            .with_min_inner_size(LogicalSize::new(480.0, 480.0));
        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .map_err(|e| format!("window: {e}"))?,
        );
        let instance = gpu::instance(Some(Box::new(event_loop.owned_display_handle())));
        let surface = instance
            .create_surface(window.clone())
            .map_err(|e| format!("surface: {e}"))?;
        let mut gpu = pollster::block_on(Gpu::new(instance, Some(&surface)))?;
        let size = window.inner_size();
        let options = SurfaceOptions {
            opaque: true,
            ..SurfaceOptions::default()
        };
        let surface =
            WindowSurface::with_options(&gpu, surface, (size.width, size.height), options)?;
        Ok(Shown {
            renderer: FrameRenderer::for_surface(&mut gpu, &surface),
            translator: Translator::new(size, window.scale_factor()),
            output: OutputState::new(),
            text: fonts::text_cache(),
            window,
            surface,
            gpu,
        })
    }

    /// Asks the worker to finish uploads and unmount; the loop ends when its view says so.
    fn quit(&self, event_loop: &ActiveEventLoop) {
        if self.commands.send(Command::Quit).is_err() {
            event_loop.exit();
        }
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let Some(s) = &mut self.shown else {
            return Ok(());
        };
        if s.gpu.is_lost() {
            return Err("the GPU device was lost".into());
        }
        let frame = match s.surface.acquire(&s.gpu)? {
            Acquired::Frame(frame) => frame,
            Acquired::Skip => return Ok(()),
            Acquired::Redraw => {
                s.window.request_redraw();
                return Ok(());
            }
        };
        let view = self.view.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let (size, scale) = (s.surface.size(), s.window.scale_factor() as f32);
        let logical = (size.0 as f32 / scale, size.1 as f32 / scale);
        let input = s.translator.take(self.start.elapsed());
        let (scene, out, commands) =
            self.shell
                .frame(&view, &input, &mut s.text, logical, keymap());
        let quit = s.output.apply(&s.window, &out, scale);
        let target = frame.texture.create_view(&Default::default());
        let params = FrameParams {
            size,
            scale,
            ..FrameParams::default()
        };
        s.renderer
            .draw(&mut s.gpu, &mut s.text, &scene, &target, params)?;
        s.window.pre_present_notify();
        s.surface.present(&s.gpu, frame);
        s.gpu.end_frame(&mut s.text);
        let (flow, now) = control_flow(out.repaint, self.start);
        event_loop.set_control_flow(flow);
        if now {
            s.window.request_redraw();
        }
        for c in commands {
            let _ = self.commands.send(c);
        }
        if quit {
            self.quit(event_loop);
        }
        Ok(())
    }
}

impl ApplicationHandler<()> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.shown.is_some() {
            return;
        }
        match Self::open(event_loop) {
            Ok(shown) => {
                shown.window.request_redraw();
                self.shown = Some(shown);
            }
            Err(e) => {
                eprintln!("{e}");
                self.exit_code = 1;
                self.quit(event_loop);
            }
        }
    }

    /// A `Repaint::At` deadline has come.
    fn new_events(&mut self, _: &ActiveEventLoop, cause: StartCause) {
        if let (StartCause::ResumeTimeReached { .. }, Some(s)) = (cause, &self.shown) {
            s.window.request_redraw();
        }
    }

    /// The worker has a new view.
    fn user_event(&mut self, event_loop: &ActiveEventLoop, (): ()) {
        if self.view.lock().unwrap_or_else(|e| e.into_inner()).quit {
            return event_loop.exit();
        }
        if let Some(s) = &self.shown {
            s.window.request_redraw();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        if event_loop.exiting() {
            return;
        }
        match &event {
            WindowEvent::CloseRequested => return self.quit(event_loop),
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.redraw(event_loop) {
                    eprintln!("render: {e}");
                    self.exit_code = 1;
                    self.quit(event_loop);
                }
                return;
            }
            _ => {}
        }
        let Some(s) = &mut self.shown else { return };
        if let WindowEvent::Resized(size) = &event {
            s.surface.resize(&s.gpu, size.width, size.height);
        }
        s.translator.window_event(&event);
        s.window.request_redraw();
    }
}

fn run() -> Result<u8, String> {
    let event_loop = EventLoop::<()>::with_user_event()
        .build()
        .map_err(|e| format!("event loop: {e}"))?;
    let proxy = event_loop.create_proxy();
    let (commands, view) = worker::spawn(move || {
        let _ = proxy.send_event(());
    })
    .map_err(|e| e.to_string())?;
    // Ctrl-C, or a log-out: a process that just dies leaves the volume mounted.
    let signal = commands.clone();
    ctrlc::set_handler(move || {
        let _ = signal.send(Command::Quit);
    })
    .map_err(|e| e.to_string())?;
    let mut app = App {
        view: view.clone(),
        commands,
        shell: Shell::default(),
        shown: None,
        start: Instant::now(),
        exit_code: 0,
    };
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("event loop: {e}"))?;
    Ok(app.exit_code)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("andromac: {e}");
            ExitCode::FAILURE
        }
    }
}
