//! Where the window was last time: saved geometry, restored at start.
//!
//! KDE Wayland gives a client no way to place its own window — there is no
//! position request in the protocol, and winit cannot even read the position
//! back — so the position side runs through KWin's scripting interface: a
//! one-shot script moves and maximises the window at start, and a second
//! script reports every geometry change back over D-Bus so a move is
//! remembered without polling anything. On an X11 session the app does both
//! by itself (`ViewportCommand` + `ViewportInfo`), with no scripts involved.

use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

/// A window rectangle on the virtual desktop, plus how it was shown.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Geom {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub maximized: bool,
    pub fullscreen: bool,
}

impl Geom {
    fn same_shape(&self, other: &Geom) -> bool {
        self.x == other.x && self.y == other.y && self.w == other.w && self.h == other.h
            && self.maximized == other.maximized && self.fullscreen == other.fullscreen
    }
}

/// `x,y,w,h,maximized,fullscreen` — the wire form, also the file form.
fn parse(s: &str) -> Option<Geom> {
    let f: Vec<&str> = s.trim().split(',').collect();
    if f.len() != 6 {
        return None;
    }
    let num = |i: usize| f[i].trim().parse::<f64>().ok();
    let (x, y, w, h) = (num(0)?, num(1)?, num(2)?, num(3)?);
    if w <= 1.0 || h <= 1.0 {
        return None;
    }
    Some(Geom {
        x: x.round() as i32,
        y: y.round() as i32,
        w: w.round() as u32,
        h: h.round() as u32,
        maximized: num(4).unwrap_or(0.0) != 0.0,
        fullscreen: num(5).unwrap_or(0.0) != 0.0,
    })
}

fn body(g: &Geom) -> String {
    format!(
        "{},{},{},{},{},{}",
        g.x,
        g.y,
        g.w,
        g.h,
        if g.maximized { 1 } else { 0 },
        if g.fullscreen { 1 } else { 0 }
    )
}

fn data_path(name: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    let dir = base.join("katecraft");
    let _ = std::fs::create_dir_all(&dir);
    Some(dir.join(name))
}

/// The geometry saved when the window was last moved or resized.
pub fn load() -> Option<Geom> {
    let path = data_path("window.txt")?;
    parse(&std::fs::read_to_string(path).ok()?)
}

pub fn save(g: &Geom) {
    if let Some(path) = data_path("window.txt") {
        if let Ok(mut f) = std::fs::File::create(path) {
            let _ = f.write_all(body(g).as_bytes());
        }
    }
}

fn on_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// The window's own name on the desktop: the binary's, so a test copy called
/// `katecraft-probe` is a different window from the real editor and neither
/// one's scripts touch the other.
fn window_name() -> String {
    match std::env::var("KATECRAFT_GEOM_KEY") {
        Ok(k) if !k.trim().is_empty() => format!("{}-{}", APP_WINDOW, k.trim()),
        _ => APP_WINDOW.to_string(),
    }
}

/// The D-Bus name geometry reports arrive on, matching `window_name()`.
fn bus_name() -> String {
    match std::env::var("KATECRAFT_GEOM_KEY") {
        Ok(k) if !k.trim().is_empty() => format!("org.kde.{}-{}", APP_WINDOW, k.trim()),
        _ => format!("org.kde.{}", APP_WINDOW),
    }
}

const APP_WINDOW: &str = "katecraft";

/// The KWin script that places the window. With a saved rectangle it moves and
/// maximalises; without one it fits the window inside the output it landed on
/// and centres it there — a default larger than the output is what leaves half
/// the editor hanging over the edge of a portrait monitor.
fn place_script(target: Option<Geom>) -> String {
    let (have, x, y, w, h, max, full) = match target {
        Some(g) => (
            "true",
            g.x,
            g.y,
            g.w as i32,
            g.h as i32,
            if g.maximized { "true" } else { "false" },
            if g.fullscreen { "true" } else { "false" },
        ),
        None => ("false", 0, 0, 0, 0, "false", "false"),
    };
    let js = r#"
const NAME = "__NAME__";
const HAVE = __HAVE__;
const X = __X__, Y = __Y__, W = __W__, H = __H__;
const MAX = __MAX__, FULL = __FULL__;

function place(w) {
    if (!w || String(w.resourceName) !== NAME) return;
    if (HAVE) {
        w.frameGeometry = { x: X, y: Y, width: W, height: H };
        if (FULL) {
            w.fullScreen = true;
        } else if (MAX) {
            w.setMaximize(true, true);
        }
        return;
    }
    const o = w.output.geometry;
    const ww = Math.min(Math.max(Math.round(o.width * 0.85), 720), o.width);
    const hh = Math.min(Math.max(Math.round(o.height * 0.85), 420), o.height);
    w.frameGeometry = {
        x: o.x + Math.round((o.width - ww) / 2),
        y: o.y + Math.round((o.height - hh) / 2),
        width: ww,
        height: hh,
    };
}

for (const w of workspace.windowList()) place(w);
workspace.windowAdded.connect(place);
"#;
    js.replace("__NAME__", &window_name())
        .replace("__HAVE__", have)
        .replace("__X__", &x.to_string())
        .replace("__Y__", &y.to_string())
        .replace("__W__", &w.to_string())
        .replace("__H__", &h.to_string())
        .replace("__MAX__", max)
        .replace("__FULL__", full)
}

/// The KWin script that keeps reporting the window's geometry, so a move or a
/// resize is remembered as it happens rather than only on a clean quit.
fn report_script() -> String {
    let js = r#"
const NAME = "__NAME__";
const BUS = "__BUS__";
const PATH = "/geometry";
const IFACE = "org.kde.katecraft.Geometry";

function send(w) {
    if (!w || String(w.resourceName) !== NAME) return;
    const g = w.frameGeometry;
    callDBus(BUS, PATH, IFACE, "Report", g.x + "," + g.y + "," + g.width + "," +
             g.height + "," + (w.maximizeMode > 0 ? 1 : 0) + "," + (w.fullScreen ? 1 : 0));
}

function hook(w) {
    if (!w || String(w.resourceName) !== NAME) return;
    send(w);
    w.frameGeometryChanged.connect(function () { send(w); });
    w.maximizedChanged.connect(function () { send(w); });
    w.fullScreenChanged.connect(function () { send(w); });
    w.outputChanged.connect(function () { send(w); });
}

for (const w of workspace.windowList()) hook(w);
workspace.windowAdded.connect(hook);
"#;
    js.replace("__NAME__", &window_name())
        .replace("__BUS__", &bus_name())
}

// ---------------------------------------------------------------- KWin bridge

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn write_script(tag: &str, body: &str) -> Option<PathBuf> {
    let path = runtime_dir().join(format!("{}-{}.js", APP_WINDOW, tag));
    std::fs::write(&path, body).ok()?;
    Some(path)
}

/// One KWin scripting call, tried a few times because KWin answers nothing
/// while it is busy placing the very window being restored.
///
/// `busctl` first: it calls the method without introspecting the object, and
/// on this KWin `qdbus6`'s introspection of `/Scripting` fails outright
/// ("Cannot find 'org.kde.kwin.Scripting' in object /Scripting") on most
/// attempts, which leaves the editor with no script loaded and no error worth
/// showing. Absolute paths only, too: a Homebrew `qdbus` may be ahead of the
/// system one in `PATH` and does not talk to this session.
fn dbus_call(method: &str, sig: &str, args: &[&str]) -> bool {
    for attempt in 0..4 {
        // busctl: `call <service> <path> <iface> <method> [signature args…]`
        let busctl = "/usr/bin/busctl";
        if std::path::Path::new(busctl).exists() {
            let mut all: Vec<String> = vec![
                "--user".into(),
                "call".into(),
                "org.kde.KWin".into(),
                "/Scripting".into(),
                "org.kde.kwin.Scripting".into(),
                method.into(),
            ];
            if !sig.is_empty() {
                all.push(sig.into());
            }
            all.extend(args.iter().map(|a| a.to_string()));
            if ran(busctl, &all) {
                return true;
            }
        }
        // qdbus6 takes the arguments without a signature.
        for tool in ["/usr/bin/qdbus6", "/usr/bin/qdbus"] {
            if !std::path::Path::new(tool).exists() {
                continue;
            }
            let mut all: Vec<String> = vec![
                "org.kde.KWin".into(),
                "/Scripting".into(),
                "org.kde.kwin.Scripting".into(),
                method.into(),
            ];
            all.extend(args.iter().map(|a| a.to_string()));
            if ran(tool, &all) {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(120 * (attempt + 1)));
    }
    false
}

fn ran(tool: &str, all: &[String]) -> bool {
    // A Homebrew `LD_LIBRARY_PATH` (Qt5 in it) makes the system Qt6 tools fail
    // to start; the desktop they talk to does not need it.
    let out = std::process::Command::new(tool)
        .env_remove("LD_LIBRARY_PATH")
        .args(all)
        .output();
    match out {
        Ok(o) => {
            if std::env::var_os("KATECRAFT_TRACE").is_some() {
                eprintln!(
                    "kwin: {tool} {all:?} -> {:?} {}",
                    o.status.code(),
                    String::from_utf8_lossy(&o.stderr).trim()
                );
            }
            o.status.success()
        }
        Err(_) => false,
    }
}

fn load_script(tag: &str, body: &str) -> bool {
    let Some(path) = write_script(tag, body) else {
        return false;
    };
    let plugin = format!("{}-{}", APP_WINDOW, tag);
    let path = path.to_string_lossy().to_string();
    // `loadScript` answers the script's id; `start` runs everything loaded
    // since the last start, so the second call is what puts it to work.
    dbus_call("loadScript", "ss", &[&path, &plugin]) && dbus_call("start", "", &[])
}

fn unload_script(tag: &str) {
    let plugin = format!("{}-{}", APP_WINDOW, tag);
    dbus_call("unloadScript", "s", &[&plugin]);
}

// ------------------------------------------------------------ D-Bus receiving

struct Sink {
    tx: Sender<Geom>,
}

#[zbus::interface(name = "org.kde.katecraft.Geometry")]
impl Sink {
    /// Called by the KWin reporting script with `x,y,w,h,maximized,fullscreen`.
    fn report(&self, geometry: String) {
        if std::env::var_os("KATECRAFT_TRACE").is_some() {
            eprintln!("geometry report: {geometry}");
        }
        if let Some(g) = parse(&geometry) {
            let _ = self.tx.send(g);
        }
    }
}

fn start_reporter(tx: Sender<Geom>) {
    std::thread::spawn(move || {
        let bus = bus_name();
        let built = zbus::blocking::connection::Builder::session()
            .and_then(|b| b.name(bus.as_str()));
        let built = match built {
            Ok(b) => b,
            Err(_) => return,
        };
        let built = match built.serve_at("/geometry", Sink { tx }) {
            Ok(b) => b,
            Err(_) => return,
        };
        let conn = match built.build() {
            Ok(c) => c,
            Err(_) => return,
        };
        // The connection dispatches on its own thread; hold it for the life of
        // the process.
        loop {
            std::thread::sleep(Duration::from_secs(600));
            let _ = conn.object_server();
        }
    });
}

// ------------------------------------------------------------------ the state

/// Geometry as it was when the window was last seen, and the plumbing that
/// keeps it up to date.
pub struct WindowState {
    /// Last geometry written to disk.
    saved: Option<Geom>,
    /// A newer geometry waiting for the write to settle (a drag sends one per
    /// frame); written once the changes stop.
    pending: Option<(Geom, Instant)>,
    /// Geometry seen while the window was still being placed.
    early: Option<Geom>,
    rx: Option<Receiver<Geom>>,
    wayland: bool,
    started: Instant,
    /// Set once the placement has been handed to KWin (or applied directly).
    placed: bool,
    on: bool,
}

impl WindowState {
    /// A window that does not remember anything (`--screenshot`).
    pub fn off() -> Self {
        Self {
            saved: None,
            pending: None,
            early: None,
            rx: None,
            wayland: false,
            started: Instant::now(),
            placed: true,
            on: false,
        }
    }

    /// Read the saved geometry and put the window where it was.
    pub fn start() -> Self {
        let saved = load();
        let wayland = on_wayland();
        let mut state = Self {
            saved,
            pending: None,
            early: None,
            rx: None,
            wayland,
            started: Instant::now(),
            placed: false,
            on: true,
        };
        if wayland {
            // Off the UI thread: the calls retry while KWin is busy, and none
            // of this should cost the window a frame of startup time.
            let (tx, rx) = mpsc::channel();
            start_reporter(tx);
            state.rx = Some(rx);
            let place = place_script(saved);
            std::thread::spawn(move || {
                // A window that was SIGTERMed left its scripts loaded; clear
                // them first so exactly one of each reports for this run.
                unload_script("place");
                unload_script("report");
                load_script("report", &report_script());
                load_script("place", &place);
            });
        }
        state
    }

    /// First frame: on X11 the window can be moved by the app itself.
    pub fn first_frame(&mut self, ctx: &egui::Context) {
        if !self.on || self.placed {
            return;
        }
        self.placed = true;
        if self.wayland {
            return; // KWin has it from here
        }
        if let Some(g) = self.saved {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                g.w as f32,
                g.h as f32,
            )));
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                g.x as f32,
                g.y as f32,
            )));
            if g.fullscreen || g.maximized {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(g.fullscreen));
            }
        }
    }

    /// Take in any geometry change and write it out once it settles.
    pub fn poll(&mut self, ctx: &egui::Context) {
        if !self.on {
            return;
        }
        self.first_frame(ctx);
        // A placement is not a move: ignore what KWin says while it settles.
        let settling = self.started.elapsed() < Duration::from_millis(700);
        let mut fresh: Option<Geom> = None;
        if let Some(rx) = self.rx.as_ref() {
            while let Ok(g) = rx.try_recv() {
                fresh = Some(g);
            }
        }
        if !self.wayland {
            fresh = ctx.input(|i| {
                let v = i.viewport();
                let r = v.outer_rect?;
                Some(Geom {
                    x: r.min.x.round() as i32,
                    y: r.min.y.round() as i32,
                    w: r.width().round().max(1.0) as u32,
                    h: r.height().round().max(1.0) as u32,
                    maximized: v.maximized.unwrap_or(false),
                    fullscreen: v.fullscreen.unwrap_or(false),
                })
            });
        }
        if let Some(g) = fresh {
            if settling {
                // The placement itself: kept as the baseline (a first run has
                // nothing saved yet, and this is the geometry it settled on),
                // but not written while KWin may still be moving the window.
                self.early = Some(g);
            } else if self.saved.map(|s| !s.same_shape(&g)).unwrap_or(true) {
                self.pending = Some((g, Instant::now()));
            }
        }
        if !settling {
            if let Some(g) = self.early.take() {
                if self.saved.map(|s| !s.same_shape(&g)).unwrap_or(true) {
                    self.pending.get_or_insert((g, Instant::now()));
                }
            }
        } else {
            ctx.request_repaint_after(Duration::from_millis(400));
        }
        if let Some((g, at)) = self.pending {
            if at.elapsed() >= Duration::from_millis(450) {
                save(&g);
                self.saved = Some(g);
                self.pending = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(500));
            }
        }
    }

    /// The scripts outlive the window otherwise, and a later launch would find
    /// two of them reporting.
    pub fn finish(&mut self) {
        if self.on && self.wayland {
            unload_script("report");
            unload_script("place");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_round_trips() {
        let g = Geom {
            x: -1080,
            y: 0,
            w: 960,
            h: 1080,
            maximized: true,
            fullscreen: false,
        };
        assert_eq!(parse(&body(&g)), Some(g));
    }

    #[test]
    fn floats_from_the_compositor_are_rounded() {
        let g = parse("120.5,256.5,960,1080,0,0").unwrap();
        assert_eq!((g.x, g.y, g.w, g.h), (121, 257, 960, 1080));
    }

    #[test]
    fn junk_is_not_geometry() {
        assert!(parse("").is_none());
        assert!(parse("1,2,3").is_none());
        assert!(parse("1,2,0,0,0,0").is_none());
        assert!(parse("a,b,c,d,e,f").is_none());
    }

    #[test]
    fn place_script_carries_the_saved_rectangle() {
        std::env::set_var("KATECRAFT_GEOM_KEY", "geottest");
        let js = place_script(Some(Geom {
            x: 1080,
            y: 0,
            w: 960,
            h: 1080,
            maximized: true,
            fullscreen: false,
        }));
        assert!(js.contains("const NAME = \"katecraft-geottest\""));
        assert!(js.contains("const X = 1080, Y = 0, W = 960, H = 1080;"));
        assert!(js.contains("const MAX = true, FULL = false;"));
        assert!(js.contains("w.setMaximize(true, true)"));
        std::env::remove_var("KATECRAFT_GEOM_KEY");
    }

    #[test]
    fn place_script_fits_an_unknown_window_inside_its_output() {
        assert!(place_script(None).contains("const HAVE = false;"));
    }
}
