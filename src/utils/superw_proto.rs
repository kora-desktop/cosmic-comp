//! Measurement prototype for the desktop overview: which path draws the
//! window pictures (A: client captures, B: the compositor over the client's
//! placeholders, C: the compositor alone), chosen at run time from
//! `$XDG_RUNTIME_DIR/superw-mode`, plus a frame log while
//! `$XDG_RUNTIME_DIR/superw-log` exists. Not for release.

use std::{
    cell::RefCell,
    collections::HashMap,
    fs::File,
    io::Write,
    path::PathBuf,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use smithay::utils::{Clock, Monotonic};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    A,
    B,
    C,
}

/// How long the prototype's opening motion runs.
pub const OPEN: Duration = Duration::from_millis(250);

struct Probe {
    mode: Mode,
    log: Option<File>,
    checked: Option<Instant>,
    opened: HashMap<String, Instant>,
}

static PROBE: LazyLock<Mutex<Probe>> = LazyLock::new(|| {
    Mutex::new(Probe {
        mode: Mode::A,
        log: None,
        checked: None,
        opened: HashMap::new(),
    })
});

thread_local! {
    // Declined live captures stay unanswered here: dropping one fails it and
    // the client asks again at once.
    static HELD: RefCell<Vec<smithay::wayland::image_copy_capture::Frame>> =
        const { RefCell::new(Vec::new()) };
}

fn dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
}

fn now_ns() -> u128 {
    Duration::from(Clock::<Monotonic>::new().now()).as_nanos()
}

fn refresh(probe: &mut Probe) {
    if probe
        .checked
        .is_some_and(|at| at.elapsed() < Duration::from_millis(500))
    {
        return;
    }
    probe.checked = Some(Instant::now());
    let Some(dir) = dir() else { return };
    probe.mode = match std::fs::read_to_string(dir.join("superw-mode"))
        .unwrap_or_default()
        .trim()
    {
        "B" | "b" => Mode::B,
        "C" | "c" => Mode::C,
        _ => Mode::A,
    };
    if dir.join("superw-log").exists() {
        if probe.log.is_none() {
            probe.log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("superw-frames.log"))
                .ok();
        }
    } else {
        probe.log = None;
    }
}

pub fn mode() -> Mode {
    let mut probe = PROBE.lock().unwrap();
    refresh(&mut probe);
    probe.mode
}

fn write(line: std::fmt::Arguments<'_>) {
    let mut probe = PROBE.lock().unwrap();
    refresh(&mut probe);
    if let Some(log) = probe.log.as_mut() {
        let _ = log.write_fmt(line);
    }
}

/// An event worth a timestamp: `M <monotonic ns> <what>`.
pub fn mark(what: &str) {
    write(format_args!("M {} {}\n", now_ns(), what));
}

/// One presented frame: `F <thread> <start ns> <elements us> <draw us> <presented ns>`.
pub fn frame(start: Duration, elements: Duration, draw: Duration, presented: Duration) {
    let thread = std::thread::current();
    write(format_args!(
        "F {} {} {} {} {}\n",
        thread.name().unwrap_or("?").replace(' ', "_"),
        start.as_nanos(),
        elements.as_micros(),
        draw.as_micros(),
        presented.as_nanos(),
    ));
}

/// The overview's opening progress on `output`, 0..=1 eased, or `None` while
/// it is closed. Marks the frame the overview first shows.
pub fn progress(output: &str, open: bool) -> Option<f32> {
    let mut probe = PROBE.lock().unwrap();
    if !open {
        probe.opened.remove(output);
        return None;
    }
    let first = !probe.opened.contains_key(output);
    let since = *probe
        .opened
        .entry(output.to_owned())
        .or_insert_with(Instant::now);
    drop(probe);
    if first {
        mark(&format!("overview-first-frame {output} mode={:?}", mode()));
    }
    let t = (since.elapsed().as_secs_f32() / OPEN.as_secs_f32()).min(1.0);
    // Ease out cubic.
    Some(1.0 - (1.0 - t).powi(3))
}

/// Whether an opening motion still needs frames.
pub fn animating() -> bool {
    let probe = PROBE.lock().unwrap();
    probe.mode != Mode::A && probe.opened.values().any(|at| at.elapsed() < OPEN)
}

/// Keep `frame` unanswered (B and C draw the pictures themselves).
pub fn hold(frame: smithay::wayland::image_copy_capture::Frame) {
    HELD.with_borrow_mut(|held| {
        if held.len() > 256 {
            held.drain(..128);
        }
        held.push(frame);
    });
}

/// Back to A: answer the held captures (dropping fails them, so they are asked again).
pub fn release_held() {
    HELD.with_borrow_mut(Vec::clear);
}
