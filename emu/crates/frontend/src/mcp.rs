//! Live MCP debug server, embedded in the running GUI.
//!
//! Lets an agent drive the emulator over the Model Context Protocol
//! (official `rmcp` SDK, streamable HTTP at `/mcp`): screenshot, read/write
//! RAM+VRAM, step frames, toggle wireframe, load a game, reset.
//!
//! The `ui_*` tools drive the window itself, the editor included: they queue
//! synthetic pointer and keyboard input one egui frame at a time and capture
//! the painted window, so an agent works in the same open editor as the user
//! and through the same tools a mouse reaches.
//!
//! ## Threading
//! The emulator (`AppState.bus`) is single-threaded and non-`Send` (wgpu), so
//! it never leaves the winit main loop. The HTTP server runs on its own thread
//! with a private tokio runtime; tool calls become [`Cmd`]s pushed over a tokio
//! mpsc channel, drained and executed against `&mut AppState` in the redraw
//! loop ([`McpBridge::drain`]). Only plain data (PNG bytes, RAM slices) crosses
//! the thread boundary, so the non-`Send` emulator and the tokio side never
//! actually share memory.
//!
//! Native-only and behind the `mcp` feature: rmcp/tokio/axum never enter the
//! wasm dep graph (see `Cargo.toml`), and the module is `cfg`-gated off wasm.

use base64::Engine as _;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::StreamableHttpService;
use rmcp::{ErrorData, ServerHandler};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

use crate::app::{self, AppState};

/// Default TCP port. Override with `PSOXIDE_MCP_PORT`.
const DEFAULT_PORT: u16 = 7355;

type Reply<T> = oneshot::Sender<Result<T, String>>;

/// A tool call, sent from the HTTP thread to the winit main loop.
enum Cmd {
    Screenshot(Reply<Vec<u8>>),
    DumpVram(Reply<Vec<u8>>),
    ReadRam {
        addr: u32,
        len: u32,
        reply: Reply<Vec<u8>>,
    },
    ReadWord {
        addr: u32,
        reply: Reply<u32>,
    },
    WriteRam {
        addr: u32,
        bytes: Vec<u8>,
        reply: Reply<usize>,
    },
    Pause(Reply<String>),
    Resume(Reply<String>),
    Step {
        frames: u32,
        reply: Reply<String>,
    },
    ToggleWireframe {
        on: Option<bool>,
        reply: Reply<bool>,
    },
    LoadGame {
        path: String,
        reply: Reply<String>,
    },
    Reset(Reply<String>),
    Status(Reply<String>),
    /// Synthetic input, one entry per egui frame.
    Ui {
        frames: Vec<UiFrame>,
        reply: Reply<String>,
    },
    /// The whole window as egui painted it, scaled to one pixel per point.
    UiScreenshot(Reply<Vec<u8>>),
}

/// The input of one egui frame.
struct UiFrame {
    events: Vec<egui::Event>,
    modifiers: egui::Modifiers,
}

/// Queued window work. Input frames are fed one per redraw; a reply marker
/// follows the frames it answers for.
enum UiItem {
    Frame(UiFrame),
    Done(Reply<String>),
    Shot(Reply<Vec<u8>>),
}

/// Receiver end, owned by the main loop. Drained every redraw.
pub struct McpBridge {
    rx: mpsc::UnboundedReceiver<Cmd>,
    ui: std::collections::VecDeque<UiItem>,
    /// A screenshot whose frame has been requested and not yet painted.
    shot: Option<Reply<Vec<u8>>>,
}

impl McpBridge {
    /// Execute every queued tool call against the live emulator. Non-blocking:
    /// returns once the queue is empty. Called from the top of `RedrawRequested`.
    pub fn drain(&mut self, state: &mut AppState) {
        while let Ok(cmd) = self.rx.try_recv() {
            match cmd {
                Cmd::Ui { frames, reply } => {
                    self.ui.extend(frames.into_iter().map(UiItem::Frame));
                    self.ui.push_back(UiItem::Done(reply));
                }
                Cmd::UiScreenshot(reply) => self.ui.push_back(UiItem::Shot(reply)),
                cmd => handle(cmd, state),
            }
        }
    }

    /// Feed the next queued input frame to egui and hand over a finished
    /// capture. Called before every paint; returns whether another redraw is
    /// needed to work through the queue.
    pub fn pump_ui(&mut self, gfx: &mut crate::gfx::Graphics) -> bool {
        if let Some(frame) = gfx.take_captured_frame() {
            if let Some(reply) = self.shot.take() {
                let _ = reply.send(png_at_point_scale(frame));
            }
        }
        while self.shot.is_none() {
            match self.ui.pop_front() {
                Some(UiItem::Frame(frame)) => {
                    let input = gfx.egui_winit.egui_input_mut();
                    input.modifiers = frame.modifiers;
                    input.events.extend(frame.events);
                    break;
                }
                Some(UiItem::Done(reply)) => {
                    let _ = reply.send(Ok("ok".to_string()));
                }
                Some(UiItem::Shot(reply)) => {
                    gfx.request_frame_capture();
                    self.shot = Some(reply);
                }
                None => break,
            }
        }
        !self.ui.is_empty() || self.shot.is_some()
    }
}

/// Start the MCP server on a background thread. Returns the bridge to store on
/// the shell, or `None` if the port could not be bound (GUI still runs).
pub fn start() -> Option<McpBridge> {
    let port = std::env::var("PSOXIDE_MCP_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_PORT);
    let (tx, rx) = mpsc::unbounded_channel();

    let spawned = std::thread::Builder::new()
        .name("psx-mcp".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    eprintln!("[mcp] runtime build failed: {e}");
                    return;
                }
            };
            rt.block_on(async move {
                let addr = format!("127.0.0.1:{port}");
                match tokio::net::TcpListener::bind(&addr).await {
                    Ok(listener) => {
                        eprintln!("[mcp] listening on http://{addr}/mcp");
                        serve(listener, tx).await;
                    }
                    Err(e) => eprintln!("[mcp] bind {addr} failed: {e} (server disabled)"),
                }
            });
        });

    match spawned {
        Ok(_) => Some(McpBridge {
            rx,
            ui: std::collections::VecDeque::new(),
            shot: None,
        }),
        Err(e) => {
            eprintln!("[mcp] thread spawn failed: {e}");
            None
        }
    }
}

/// Mount the MCP service on an axum router and serve it until the listener dies.
async fn serve(listener: tokio::net::TcpListener, tx: mpsc::UnboundedSender<Cmd>) {
    let service = StreamableHttpService::new(
        move || Ok(PsxMcp { tx: tx.clone() }),
        Arc::new(LocalSessionManager::default()),
        Default::default(),
    );
    let router = axum::Router::new().nest_service("/mcp", service);
    if let Err(e) = axum::serve(listener, router).await {
        eprintln!("[mcp] serve error: {e}");
    }
}

// ---------------------------------------------------------------------------
// Main-loop command execution (runs with &mut AppState, on the winit thread).
// ---------------------------------------------------------------------------

fn handle(cmd: Cmd, state: &mut AppState) {
    match cmd {
        Cmd::Screenshot(reply) => {
            let _ = reply.send(screenshot(state));
        }
        Cmd::DumpVram(reply) => {
            let _ = reply.send(dump_vram(state));
        }
        Cmd::ReadRam { addr, len, reply } => {
            let _ = reply.send(read_ram(state, addr, len));
        }
        Cmd::ReadWord { addr, reply } => {
            // read_ram clamps at the end of the RAM window, so a read near
            // the top can return fewer than 4 bytes -- error instead of
            // indexing past the slice (a panic here kills the GUI thread).
            let _ = reply.send(read_ram(state, addr, 4).and_then(|b| {
                let b: [u8; 4] = b
                    .try_into()
                    .map_err(|_| "address too close to the end of RAM".to_string())?;
                Ok(u32::from_le_bytes(b))
            }));
        }
        Cmd::WriteRam { addr, bytes, reply } => {
            let _ = reply.send(write_ram(state, addr, &bytes));
        }
        Cmd::Pause(reply) => {
            state.running = false;
            state.menu.sync_run_label(false);
            let _ = reply.send(Ok("paused".into()));
        }
        Cmd::Resume(reply) => {
            let msg = if state.bus.is_some() {
                state.running = true;
                state.menu.sync_run_label(true);
                "running".to_string()
            } else {
                "no game loaded".to_string()
            };
            let _ = reply.send(Ok(msg));
        }
        Cmd::Step { frames, reply } => {
            let _ = reply.send(step(state, frames));
        }
        Cmd::ToggleWireframe { on, reply } => {
            let _ = reply.send(match state.bus.as_mut() {
                Some(bus) => {
                    let next = on.unwrap_or(!bus.gpu.wireframe_enabled);
                    bus.gpu.wireframe_enabled = next;
                    Ok(next)
                }
                None => Err("no game loaded".into()),
            });
        }
        Cmd::LoadGame { path, reply } => {
            let _ = reply.send(load_game(state, &path));
        }
        Cmd::Reset(reply) => {
            let _ = reply.send(match state.current_game.clone() {
                Some(entry) => state
                    .launch_entry(&entry)
                    .map(|_| format!("reset {}", entry.title)),
                None => Err("no current game to reset".into()),
            });
        }
        Cmd::Status(reply) => {
            let _ = reply.send(Ok(status(state)));
        }
        // Window work is queued by `McpBridge::drain`, never executed here.
        Cmd::Ui { reply, .. } => {
            let _ = reply.send(Err("window input was not queued".to_string()));
        }
        Cmd::UiScreenshot(reply) => {
            let _ = reply.send(Err("window capture was not queued".to_string()));
        }
    }
}

fn screenshot(state: &AppState) -> Result<Vec<u8>, String> {
    let bus = state.bus.as_ref().ok_or("no game loaded")?;
    let (rgba, w, h) = bus.gpu.display_rgba8();
    png_from_rgba(&rgba, w, h)
}

fn dump_vram(state: &AppState) -> Result<Vec<u8>, String> {
    let bus = state.bus.as_ref().ok_or("no game loaded")?;
    let words = bus.gpu.vram.words();
    const W: u32 = 1024;
    const H: u32 = 512;
    let mut rgba = Vec::with_capacity((W * H * 4) as usize);
    for &px in words.iter().take((W * H) as usize) {
        let (r, g, b) = bgr555_to_rgb8(px);
        rgba.extend_from_slice(&[r, g, b, 255]);
    }
    png_from_rgba(&rgba, W, H)
}

/// Reads go through the raw RAM slice (no MMIO side effects). `addr` is masked
/// to the 2 MB main-RAM window, so KUSEG/KSEG0/KSEG1 mirrors all resolve.
fn read_ram(state: &AppState, addr: u32, len: u32) -> Result<Vec<u8>, String> {
    let bus = state.bus.as_ref().ok_or("no game loaded")?;
    let ram = bus.ram();
    let start = (addr as usize) & (ram.len() - 1);
    let len = (len as usize).min(64 * 1024); // ponytail: cap a single read at 64 KiB
    let end = (start + len).min(ram.len());
    Ok(ram[start..end].to_vec())
}

/// Writes go through `bus.write8` so mirrors and any write-side bookkeeping are
/// honored. A RAM address writes RAM; an I/O address would hit MMIO (caller's
/// responsibility, same as a real debugger).
fn write_ram(state: &mut AppState, addr: u32, bytes: &[u8]) -> Result<usize, String> {
    let bus = state.bus.as_mut().ok_or("no game loaded")?;
    for (i, &b) in bytes.iter().enumerate() {
        bus.write8(addr.wrapping_add(i as u32), b);
    }
    Ok(bytes.len())
}

fn step(state: &mut AppState, frames: u32) -> Result<String, String> {
    if state.bus.is_none() {
        return Err("no game loaded".into());
    }
    // Step even while paused: this is the debugger advance, independent of the
    // run loop. Cap to keep a runaway request from stalling the UI for minutes.
    let frames = frames.clamp(1, 6000); // ponytail: ~100s at 60fps ceiling
    let mut instructions = 0u64;
    let mut vblanks = 0u64;
    for _ in 0..frames {
        let r = app::step_one_frame(state);
        instructions += r.instructions;
        vblanks += r.vblanks;
    }
    Ok(format!(
        "stepped {frames} frame(s): {instructions} instructions, {vblanks} vblanks"
    ))
}

fn load_game(state: &mut AppState, path: &str) -> Result<String, String> {
    use psoxide_settings::library::{GameKind, LibraryEntry, Region};
    use std::path::PathBuf;

    let path = PathBuf::from(path);
    let meta = std::fs::metadata(&path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let kind = match ext.as_str() {
        "exe" => GameKind::Exe,
        "cue" => GameKind::DiscCue,
        "ccd" => GameKind::DiscCcd,
        "iso" => GameKind::DiscIso,
        "bin" | "img" => GameKind::DiscBin,
        other => return Err(format!("unsupported extension: .{other}")),
    };
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("mcp-game")
        .to_string();
    // The id only names the per-game save dir; the file path is the identity a
    // debug session cares about, so a path-derived id is stable enough here.
    let id = format!("mcp-{:016x}", fnv1a(path.to_string_lossy().as_bytes()));
    let entry = LibraryEntry {
        id,
        path: path.clone(),
        kind,
        title: stem.clone(),
        region: Region::Unknown,
        size: meta.len(),
        mtime: 0,
        diagnostic: None,
    };
    state.launch_entry(&entry)?;
    // The GUI launch path closes the Menu overlay in `apply_menu_action::
    // LaunchGame`; mirror that here so an MCP-loaded game is actually
    // visible in the window (and the paused redraw scheduler doesn't hold
    // the active tick for an overlay nobody opened).
    state.menu.open = false;
    Ok(format!("loaded {stem}"))
}

fn status(state: &AppState) -> String {
    match state.bus.as_ref() {
        Some(bus) => {
            let (_, w, h) = bus.gpu.display_rgba8();
            format!(
                "{{\"running\":{},\"pc\":\"0x{:08x}\",\"cycles\":{},\"wireframe\":{},\"display\":\"{w}x{h}\",\"game\":{:?}}}",
                state.running,
                state.cpu.pc(),
                bus.cycles(),
                bus.gpu.wireframe_enabled,
                state.current_game.as_ref().map(|e| e.title.as_str()),
            )
        }
        None => "{\"running\":false,\"game\":null}".into(),
    }
}

// --- small helpers ---------------------------------------------------------

fn bgr555_to_rgb8(px: u16) -> (u8, u8, u8) {
    let r5 = (px & 0x1f) as u8;
    let g5 = ((px >> 5) & 0x1f) as u8;
    let b5 = ((px >> 10) & 0x1f) as u8;
    let ex = |c: u8| (c << 3) | (c >> 2);
    (ex(r5), ex(g5), ex(b5))
}

fn png_from_rgba(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    let img = image::RgbaImage::from_raw(w, h, rgba.to_vec())
        .ok_or("rgba buffer does not match dimensions")?;
    let mut png = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| format!("png encode: {e}"))?;
    Ok(png.into_inner())
}

/// Encode a captured window frame with one pixel per egui point, so a
/// coordinate read off the picture is the coordinate the `ui_*` tools take.
fn png_at_point_scale(frame: crate::gfx::CapturedFrame) -> Result<Vec<u8>, String> {
    let img = image::RgbaImage::from_raw(frame.width, frame.height, frame.rgba)
        .ok_or("captured frame does not match its dimensions")?;
    let scale = frame.pixels_per_point.max(0.01);
    let (w, h) = (
        ((frame.width as f32 / scale).round() as u32).max(1),
        ((frame.height as f32 / scale).round() as u32).max(1),
    );
    let img = if (w, h) == (frame.width, frame.height) {
        img
    } else {
        image::imageops::resize(&img, w, h, image::imageops::FilterType::Triangle)
    };
    let mut png = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| format!("png encode: {e}"))?;
    Ok(png.into_inner())
}

// --- synthetic input --------------------------------------------------------

/// `"Cmd+Shift+Z"` style modifiers. Cmd is the platform command key.
fn parse_modifiers(names: &[&str]) -> Result<egui::Modifiers, String> {
    let mut m = egui::Modifiers::NONE;
    for name in names {
        match name.to_ascii_lowercase().as_str() {
            "cmd" | "command" | "meta" | "super" => {
                m.command = true;
                if cfg!(target_os = "macos") {
                    m.mac_cmd = true;
                } else {
                    m.ctrl = true;
                }
            }
            "ctrl" | "control" => {
                m.ctrl = true;
                if !cfg!(target_os = "macos") {
                    m.command = true;
                }
            }
            "shift" => m.shift = true,
            "alt" | "option" | "opt" => m.alt = true,
            other => {
                return Err(format!(
                    "unknown modifier `{other}` (cmd, ctrl, shift, alt)"
                ))
            }
        }
    }
    Ok(m)
}

fn modifiers_of(spec: Option<&str>) -> Result<egui::Modifiers, String> {
    match spec.map(str::trim).filter(|s| !s.is_empty()) {
        Some(spec) => parse_modifiers(&spec.split('+').map(str::trim).collect::<Vec<_>>()),
        None => Ok(egui::Modifiers::NONE),
    }
}

fn button_of(name: Option<&str>) -> Result<egui::PointerButton, String> {
    match name.unwrap_or("left").to_ascii_lowercase().as_str() {
        "left" | "primary" => Ok(egui::PointerButton::Primary),
        "right" | "secondary" => Ok(egui::PointerButton::Secondary),
        "middle" => Ok(egui::PointerButton::Middle),
        other => Err(format!("unknown button `{other}` (left, right, middle)")),
    }
}

fn frame(events: Vec<egui::Event>, modifiers: egui::Modifiers) -> UiFrame {
    UiFrame { events, modifiers }
}

/// A closing frame with no modifiers held, so the effect of the frames
/// before it is painted and a synthetic Shift does not outlive its gesture.
fn settle() -> UiFrame {
    frame(Vec::new(), egui::Modifiers::NONE)
}

fn button_event(
    pos: egui::Pos2,
    button: egui::PointerButton,
    pressed: bool,
    modifiers: egui::Modifiers,
) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button,
        pressed,
        modifiers,
    }
}

fn click_frames(
    pos: egui::Pos2,
    button: egui::PointerButton,
    count: u32,
    modifiers: egui::Modifiers,
) -> Vec<UiFrame> {
    let mut frames = vec![frame(vec![egui::Event::PointerMoved(pos)], modifiers)];
    for _ in 0..count.clamp(1, 3) {
        frames.push(frame(
            vec![button_event(pos, button, true, modifiers)],
            modifiers,
        ));
        frames.push(frame(
            vec![button_event(pos, button, false, modifiers)],
            modifiers,
        ));
    }
    frames.push(settle());
    frames
}

/// Press at the first point, move through the rest in `steps` moves per
/// segment, release at the last.
fn drag_frames(
    path: &[egui::Pos2],
    steps: u32,
    button: egui::PointerButton,
    modifiers: egui::Modifiers,
) -> Result<Vec<UiFrame>, String> {
    let (Some(&first), Some(&last)) = (path.first(), path.last()) else {
        return Err("a drag needs at least two points".to_string());
    };
    if path.len() < 2 {
        return Err("a drag needs at least two points".to_string());
    }
    let steps = steps.clamp(1, 60);
    let mut frames = vec![
        frame(vec![egui::Event::PointerMoved(first)], modifiers),
        frame(
            vec![button_event(first, button, true, modifiers)],
            modifiers,
        ),
    ];
    for pair in path.windows(2) {
        for i in 1..=steps {
            let pos = pair[0].lerp(pair[1], i as f32 / steps as f32);
            frames.push(frame(vec![egui::Event::PointerMoved(pos)], modifiers));
        }
    }
    frames.push(frame(
        vec![button_event(last, button, false, modifiers)],
        modifiers,
    ));
    frames.push(settle());
    Ok(frames)
}

/// `"Space"`, `"Cmd+Z"`, `"Shift+Delete"`: the last part is the key, by
/// egui's key name; the parts before it are modifiers.
fn key_frames(spec: &str) -> Result<Vec<UiFrame>, String> {
    let parts: Vec<&str> = spec.split('+').map(str::trim).collect();
    let (name, mods) = parts.split_last().ok_or("empty key")?;
    let modifiers = parse_modifiers(mods)?;
    let key = egui::Key::from_name(name)
        .ok_or_else(|| format!("unknown key `{name}` (egui key names: A, 1, Enter, Escape, Space, Tab, Delete, ArrowUp, F1, ...)"))?;
    let event = |pressed| egui::Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers,
    };
    Ok(vec![
        frame(vec![event(true)], modifiers),
        frame(vec![event(false)], modifiers),
        settle(),
    ])
}

use psx_hw::hash::fnv1a_64 as fnv1a;

// ---------------------------------------------------------------------------
// rmcp server: tool surface. Each tool sends a Cmd and awaits the reply.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct PsxMcp {
    tx: mpsc::UnboundedSender<Cmd>,
}

impl PsxMcp {
    /// Send a command to the main loop and await its reply, mapping the transport
    /// and tool errors into rmcp's error type.
    async fn call<T, F>(&self, make: F) -> Result<T, ErrorData>
    where
        F: FnOnce(Reply<T>) -> Cmd,
    {
        let (rtx, rrx) = oneshot::channel();
        self.tx
            .send(make(rtx))
            .map_err(|_| ErrorData::internal_error("emulator loop is gone", None))?;
        rrx.await
            .map_err(|_| ErrorData::internal_error("emulator dropped the request", None))?
            .map_err(|e| ErrorData::internal_error(e, None))
    }
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ReadRamReq {
    /// Guest address (masked to the 2 MB main-RAM window).
    addr: u32,
    /// Number of bytes to read (max 65536).
    len: u32,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct AddrReq {
    /// Guest address (masked to the 2 MB main-RAM window).
    addr: u32,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct WriteRamReq {
    /// Guest address to start writing at.
    addr: u32,
    /// Bytes to write, as a hex string (e.g. "deadbeef" or "de ad be ef").
    hex: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct StepReq {
    /// Number of video frames to advance (1..=6000).
    frames: u32,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ToggleWireframeReq {
    /// Desired state. Omit to toggle the current value.
    on: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct LoadGameReq {
    /// Absolute path to a disc image (.cue/.bin/.iso/.ccd) or PSX-EXE (.exe).
    path: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct UiClickReq {
    /// Window position in egui points: the pixel position in a `ui_screenshot`.
    x: f32,
    y: f32,
    /// left (default), right or middle.
    button: Option<String>,
    /// 1 (default), 2 for a double click, 3 for a triple click.
    count: Option<u32>,
    /// Held modifiers, e.g. "Shift" or "Cmd+Alt".
    modifiers: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct UiDragReq {
    /// Two or more `[x, y]` points in egui points: press at the first, move
    /// through the rest, release at the last.
    path: Vec<[f32; 2]>,
    /// Pointer moves per segment (default 8). More is a slower, smoother drag.
    steps: Option<u32>,
    /// left (default), right or middle.
    button: Option<String>,
    /// Held modifiers, e.g. "Shift" or "Cmd+Alt".
    modifiers: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct UiMoveReq {
    x: f32,
    y: f32,
    /// Held modifiers, e.g. "Alt".
    modifiers: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct UiScrollReq {
    x: f32,
    y: f32,
    /// Scroll in points; positive dy scrolls the content down the screen.
    dx: Option<f32>,
    dy: f32,
    /// Held modifiers, e.g. "Cmd" to zoom where the view supports it.
    modifiers: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct UiKeyReq {
    /// A key or shortcut by egui key name: "Space", "Escape", "Enter", "R", "Cmd+Z", "Shift+Delete".
    key: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct UiTypeReq {
    /// Text typed into the focused field.
    text: String,
}

fn bad_request(message: String) -> ErrorData {
    ErrorData::invalid_params(message, None)
}

fn png_result(png: Vec<u8>) -> CallToolResult {
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
    CallToolResult::success(vec![ContentBlock::image(b64, "image/png")])
}

fn text_result(s: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(s.into())])
}

#[rmcp::tool_router]
impl PsxMcp {
    #[rmcp::tool(description = "PNG screenshot of the current PSX display output.")]
    async fn screenshot(&self) -> Result<CallToolResult, ErrorData> {
        Ok(png_result(self.call(Cmd::Screenshot).await?))
    }

    #[rmcp::tool(description = "PNG dump of the full 1024x512 VRAM (BGR555 -> RGB).")]
    async fn dump_vram(&self) -> Result<CallToolResult, ErrorData> {
        Ok(png_result(self.call(Cmd::DumpVram).await?))
    }

    #[rmcp::tool(description = "Read bytes from main RAM. Returns a hex string.")]
    async fn read_ram(
        &self,
        Parameters(ReadRamReq { addr, len }): Parameters<ReadRamReq>,
    ) -> Result<CallToolResult, ErrorData> {
        let bytes = self.call(|reply| Cmd::ReadRam { addr, len, reply }).await?;
        Ok(text_result(hex(&bytes)))
    }

    #[rmcp::tool(description = "Read a 32-bit little-endian word from main RAM.")]
    async fn read_word(
        &self,
        Parameters(AddrReq { addr }): Parameters<AddrReq>,
    ) -> Result<CallToolResult, ErrorData> {
        let word = self.call(|reply| Cmd::ReadWord { addr, reply }).await?;
        Ok(text_result(format!("0x{word:08x}")))
    }

    #[rmcp::tool(description = "Write hex bytes into main RAM at addr.")]
    async fn write_ram(
        &self,
        Parameters(WriteRamReq { addr, hex }): Parameters<WriteRamReq>,
    ) -> Result<CallToolResult, ErrorData> {
        let bytes = parse_hex(&hex).map_err(|e| ErrorData::invalid_params(e, None))?;
        let n = self
            .call(|reply| Cmd::WriteRam { addr, bytes, reply })
            .await?;
        Ok(text_result(format!("wrote {n} bytes at 0x{addr:08x}")))
    }

    #[rmcp::tool(description = "Pause emulation (stop the run loop).")]
    async fn pause(&self) -> Result<CallToolResult, ErrorData> {
        Ok(text_result(self.call(Cmd::Pause).await?))
    }

    #[rmcp::tool(description = "Resume emulation at full speed.")]
    async fn resume(&self) -> Result<CallToolResult, ErrorData> {
        Ok(text_result(self.call(Cmd::Resume).await?))
    }

    #[rmcp::tool(description = "Advance emulation by N video frames, even while paused.")]
    async fn step(
        &self,
        Parameters(StepReq { frames }): Parameters<StepReq>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(text_result(
            self.call(|reply| Cmd::Step { frames, reply }).await?,
        ))
    }

    #[rmcp::tool(description = "Toggle the GPU wireframe render mode. Omit `on` to flip it.")]
    async fn toggle_wireframe(
        &self,
        Parameters(ToggleWireframeReq { on }): Parameters<ToggleWireframeReq>,
    ) -> Result<CallToolResult, ErrorData> {
        let now = self
            .call(|reply| Cmd::ToggleWireframe { on, reply })
            .await?;
        Ok(text_result(format!("wireframe = {now}")))
    }

    #[rmcp::tool(description = "Boot a disc image (.cue/.bin/.iso/.ccd) or PSX-EXE by path.")]
    async fn load_game(
        &self,
        Parameters(LoadGameReq { path }): Parameters<LoadGameReq>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(text_result(
            self.call(|reply| Cmd::LoadGame { path, reply }).await?,
        ))
    }

    #[rmcp::tool(description = "Reboot the currently loaded game.")]
    async fn reset(&self) -> Result<CallToolResult, ErrorData> {
        Ok(text_result(self.call(Cmd::Reset).await?))
    }

    #[rmcp::tool(description = "Emulator status: run state, PC, cycles, wireframe, display, game.")]
    async fn status(&self) -> Result<CallToolResult, ErrorData> {
        Ok(text_result(self.call(Cmd::Status).await?))
    }

    #[rmcp::tool(
        description = "PNG of the whole window as painted (editor UI included), one pixel per egui point: read coordinates for the other ui_* tools straight off it."
    )]
    async fn ui_screenshot(&self) -> Result<CallToolResult, ErrorData> {
        Ok(png_result(self.call(Cmd::UiScreenshot).await?))
    }

    #[rmcp::tool(description = "Click in the window at a point (egui points).")]
    async fn ui_click(
        &self,
        Parameters(req): Parameters<UiClickReq>,
    ) -> Result<CallToolResult, ErrorData> {
        let modifiers = modifiers_of(req.modifiers.as_deref()).map_err(bad_request)?;
        let button = button_of(req.button.as_deref()).map_err(bad_request)?;
        let frames = click_frames(
            egui::pos2(req.x, req.y),
            button,
            req.count.unwrap_or(1),
            modifiers,
        );
        self.ui(frames).await
    }

    #[rmcp::tool(
        description = "Drag in the window: press at the first point of `path`, move through the rest, release at the last (egui points)."
    )]
    async fn ui_drag(
        &self,
        Parameters(req): Parameters<UiDragReq>,
    ) -> Result<CallToolResult, ErrorData> {
        let modifiers = modifiers_of(req.modifiers.as_deref()).map_err(bad_request)?;
        let button = button_of(req.button.as_deref()).map_err(bad_request)?;
        let path: Vec<egui::Pos2> = req.path.iter().map(|p| egui::pos2(p[0], p[1])).collect();
        let frames =
            drag_frames(&path, req.steps.unwrap_or(8), button, modifiers).map_err(bad_request)?;
        self.ui(frames).await
    }

    #[rmcp::tool(
        description = "Move the pointer to a point without pressing (hover, tool previews)."
    )]
    async fn ui_move(
        &self,
        Parameters(req): Parameters<UiMoveReq>,
    ) -> Result<CallToolResult, ErrorData> {
        let modifiers = modifiers_of(req.modifiers.as_deref()).map_err(bad_request)?;
        let pos = egui::pos2(req.x, req.y);
        // The modifiers stay held with the pointer: no settling frame.
        self.ui(vec![frame(vec![egui::Event::PointerMoved(pos)], modifiers)])
            .await
    }

    #[rmcp::tool(
        description = "Scroll the wheel at a point (points; positive dy scrolls content down the screen)."
    )]
    async fn ui_scroll(
        &self,
        Parameters(req): Parameters<UiScrollReq>,
    ) -> Result<CallToolResult, ErrorData> {
        let modifiers = modifiers_of(req.modifiers.as_deref()).map_err(bad_request)?;
        let pos = egui::pos2(req.x, req.y);
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(req.dx.unwrap_or(0.0), req.dy),
            modifiers,
        };
        self.ui(vec![
            frame(vec![egui::Event::PointerMoved(pos)], modifiers),
            frame(vec![wheel], modifiers),
            settle(),
        ])
        .await
    }

    #[rmcp::tool(
        description = "Press a key or shortcut: \"Space\", \"Escape\", \"R\", \"Cmd+Z\", \"Shift+Delete\"."
    )]
    async fn ui_key(
        &self,
        Parameters(req): Parameters<UiKeyReq>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ui(key_frames(&req.key).map_err(bad_request)?).await
    }

    #[rmcp::tool(description = "Type text into the focused field.")]
    async fn ui_type(
        &self,
        Parameters(req): Parameters<UiTypeReq>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ui(vec![
            frame(vec![egui::Event::Text(req.text)], egui::Modifiers::NONE),
            settle(),
        ])
        .await
    }
}

impl PsxMcp {
    /// Queue input frames and answer once the window has taken them all.
    async fn ui(&self, frames: Vec<UiFrame>) -> Result<CallToolResult, ErrorData> {
        let reply = self.call(|reply| Cmd::Ui { frames, reply }).await?;
        Ok(text_result(reply))
    }
}

#[rmcp::tool_handler(
    name = "psoxide",
    version = "0.1.0",
    instructions = "Drive the live PSoXide PS1 emulator: screenshot, dump_vram, read_ram/read_word/write_ram, pause/resume/step, toggle_wireframe, load_game, reset, status. Drive the open window, the editor included, as a user would: ui_screenshot (one pixel per point), then ui_click, ui_drag, ui_move, ui_scroll, ui_key, ui_type with coordinates read off it."
)]
impl ServerHandler for PsxMcp {}

// --- hex helpers -----------------------------------------------------------

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn parse_hex(s: &str) -> Result<Vec<u8>, String> {
    let cleaned: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if !cleaned.len().is_multiple_of(2) {
        return Err("hex string must have an even number of digits".into());
    }
    (0..cleaned.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&cleaned[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shortcut_is_modifiers_then_one_key_pressed_and_released() {
        let frames = key_frames("Cmd+Shift+Z").unwrap();
        // Down, up, and a frame that lets go of the modifiers.
        assert_eq!(frames.len(), 3);
        for (frame, down) in frames.iter().zip([true, false]) {
            assert!(frame.modifiers.command && frame.modifiers.shift);
            assert!(matches!(
                frame.events[..],
                [egui::Event::Key { key: egui::Key::Z, pressed, .. }] if pressed == down
            ));
        }
        assert_eq!(frames[2].modifiers, egui::Modifiers::NONE);
        assert!(frames[2].events.is_empty());
        assert!(key_frames("Cmd+NoSuchKey").is_err());
        assert!(key_frames("Hyper+Z").is_err());
    }

    #[test]
    fn a_drag_presses_at_the_first_point_and_releases_at_the_last() {
        let path = [egui::pos2(10.0, 10.0), egui::pos2(30.0, 10.0)];
        let frames = drag_frames(
            &path,
            2,
            egui::PointerButton::Primary,
            egui::Modifiers::NONE,
        )
        .unwrap();
        // Move there, press, two moves along the segment, release, settle.
        assert_eq!(frames.len(), 6);
        assert!(matches!(
            frames[1].events[..],
            [egui::Event::PointerButton { pos, pressed: true, .. }] if pos == path[0]
        ));
        assert!(matches!(
            frames[2].events[..],
            [egui::Event::PointerMoved(pos)] if pos == egui::pos2(20.0, 10.0)
        ));
        assert!(matches!(
            frames[4].events[..],
            [egui::Event::PointerButton { pos, pressed: false, .. }] if pos == path[1]
        ));
        assert!(drag_frames(
            &path[..1],
            2,
            egui::PointerButton::Primary,
            egui::Modifiers::NONE
        )
        .is_err());
    }

    #[test]
    fn a_click_count_is_held_to_a_triple_click() {
        let at = egui::pos2(5.0, 5.0);
        let presses = |count| {
            click_frames(
                at,
                egui::PointerButton::Primary,
                count,
                egui::Modifiers::NONE,
            )
            .iter()
            .flat_map(|f| &f.events)
            .filter(|e| matches!(e, egui::Event::PointerButton { pressed: true, .. }))
            .count()
        };
        assert_eq!(presses(0), 1);
        assert_eq!(presses(2), 2);
        assert_eq!(presses(9), 3);
    }

    #[test]
    fn parse_hex_roundtrips_and_ignores_whitespace() {
        assert_eq!(parse_hex("deadbeef").unwrap(), vec![0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(
            parse_hex("de ad be ef").unwrap(),
            vec![0xde, 0xad, 0xbe, 0xef]
        );
        assert_eq!(hex(&[0xde, 0xad]), "dead");
        assert!(parse_hex("abc").is_err()); // odd length
        assert!(parse_hex("zz").is_err()); // non-hex
    }

    #[test]
    fn bgr555_endpoints() {
        assert_eq!(bgr555_to_rgb8(0x0000), (0, 0, 0));
        assert_eq!(bgr555_to_rgb8(0x7fff), (255, 255, 255)); // all 5-bit channels max
        assert_eq!(bgr555_to_rgb8(0x001f), (255, 0, 0)); // red channel only
        assert_eq!(bgr555_to_rgb8(0x7c00), (0, 0, 255)); // blue channel only
    }

    /// End-to-end: the axum + rmcp stack actually binds, completes the MCP
    /// `initialize` handshake, and lists our tools. Uses a raw HTTP client so
    /// no extra deps; drives the real `serve()` path on an ephemeral port.
    #[tokio::test]
    async fn server_initializes_and_lists_tools() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel(); // no commands are issued by list/init
        tokio::spawn(async move { serve(listener, tx).await });

        // POST a JSON-RPC `initialize`. Streamable-HTTP replies with an SSE body
        // and a Mcp-Session-Id header we reuse for the follow-up tools/list.
        async fn post(addr: std::net::SocketAddr, body: &str, session: Option<&str>) -> String {
            let mut req = format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
                 Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n",
                body.len()
            );
            if let Some(s) = session {
                req.push_str(&format!("Mcp-Session-Id: {s}\r\n"));
            }
            req.push_str("Connection: close\r\n\r\n");
            req.push_str(body);
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).await.unwrap();
            resp
        }

        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#;
        let resp = post(addr, init, None).await;
        assert!(resp.contains("200 OK"), "initialize failed: {resp}");
        assert!(resp.contains("protocolVersion"), "no init result: {resp}");
        let session = resp
            .lines()
            .find_map(|l| {
                l.strip_prefix("mcp-session-id: ")
                    .or_else(|| l.strip_prefix("Mcp-Session-Id: "))
            })
            .map(|s| s.trim().to_string())
            .expect("server returned no session id");

        // The spec requires a `notifications/initialized` before other calls.
        let _ = post(
            addr,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            Some(&session),
        )
        .await;

        let list = post(
            addr,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
            Some(&session),
        )
        .await;
        for tool in [
            "screenshot",
            "ui_screenshot",
            "ui_click",
            "ui_drag",
            "ui_move",
            "ui_scroll",
            "ui_key",
            "ui_type",
            "toggle_wireframe",
            "read_ram",
            "load_game",
            "status",
        ] {
            assert!(list.contains(tool), "tools/list missing {tool}: {list}");
        }
    }
}
