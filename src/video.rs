//! Plays videos inside the page.
//!
//! mpv does the work: it finds the stream (through yt-dlp for sites such as
//! YouTube), decodes it, plays the sound and keeps both in step. Its Kitty video
//! output is plain RGB in base64, whatever the terminal, so we read that from a
//! pipe and draw each frame the way this terminal can show it: Kitty graphics,
//! Sixel or half blocks. Frames the terminal has no time for are dropped.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use blitz_dom::NodeId;
use image::RgbImage;
use serde_json::{Value, json};
use url::Url;

use crate::gfx::{CellPx, MAX_SIXEL_SIDE, Protocol, median_cut};
use crate::paint::{Grid, VIDEO};

/// Most pixels we ask mpv for; larger boxes are scaled up from this. Kitty scales
/// well by itself, and has to be sent every pixel in full.
const MAX_SIXEL_PX: u32 = 1280 * 720;
const MAX_KITTY_PX: u32 = 960 * 540;
/// The same for mpv before 0.40, whose Kitty output gets very slow with size.
const MAX_OLD_MPV_PX: u32 = 640 * 360;

/// Most pixels in one Sixel picture for xterm.
const MAX_XTERM_PX: u32 = 300_000;

/// Where the video is shown.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    /// In the box of this element.
    Node(NodeId),
    /// Over the whole page area.
    Full,
}

/// Some cells of the video box: where they are on the terminal and in the box.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rect {
    pub at: (u16, u16),
    pub from: (u16, u16),
    pub size: (u16, u16),
}

/// How the video box looks on screen right now.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct View {
    pub protocol: Protocol,
    pub cell: CellPx,
    /// Size of the whole box in cells.
    pub cols: u16,
    pub rows: u16,
    pub rects: Vec<Rect>,
}

impl View {
    /// Find the video cells of a grid whose first row is terminal row `top`.
    /// Cells that something was painted over are left out.
    pub fn of(grid: &Grid, top: u16, protocol: Protocol, cell: CellPx) -> Option<View> {
        let bx = grid.video?;
        let (mut max_w, mut max_h) = (u16::MAX, u16::MAX);
        if protocol == Protocol::Sixel && std::env::var_os("XTERM_VERSION").is_some() {
            // xterm cuts wide pictures off and ignores those of much over half a
            // megabyte, so it gets the frame in pieces.
            let cells = |px: u32, cell: u32| (px / cell).clamp(1, u16::MAX as u32) as u16;
            max_w = cells(MAX_SIXEL_SIDE, cell.0);
            max_h = cells(MAX_XTERM_PX / MAX_SIXEL_SIDE, cell.1);
        }
        let i = |x: u16, y: u16| y as usize * grid.w as usize + x as usize;
        let mut free: Vec<bool> = grid.cells.iter().map(|c| c.img == VIDEO).collect();
        let mut rects = Vec::new();
        for y in 0..grid.h {
            for x in 0..grid.w {
                if !free[i(x, y)] {
                    continue;
                }
                let mut w = 1;
                while w < max_w && x + w < grid.w && free[i(x + w, y)] {
                    w += 1;
                }
                let mut h = 1;
                while h < max_h && y + h < grid.h && free[i(x, y + h)..i(x, y + h) + w as usize].iter().all(|f| *f) {
                    h += 1;
                }
                for yy in y..y + h {
                    free[i(x, yy)..i(x, yy) + w as usize].fill(false);
                }
                rects.push(Rect {
                    at: (x, y + top),
                    from: ((x as i32 - bx.x) as u16, (y as i32 - bx.y) as u16),
                    size: (w, h),
                });
            }
        }
        (!rects.is_empty()).then_some(View { protocol, cell, cols: bx.cols, rows: bx.rows, rects })
    }

    /// The frame size to ask mpv for.
    fn frame_size(&self, old_mpv: bool) -> (u32, u32) {
        if self.protocol == Protocol::Blocks {
            return (self.cols as u32, self.rows as u32 * 2);
        }
        let (w, h) = ((self.cols as u32 * self.cell.0) as f64, (self.rows as u32 * self.cell.1) as f64);
        let most = match self.protocol {
            _ if old_mpv => MAX_OLD_MPV_PX,
            Protocol::Kitty => MAX_KITTY_PX,
            _ => MAX_SIXEL_PX,
        };
        let k = (most as f64 / (w * h)).sqrt().min(1.0);
        ((w * k).round().max(1.0) as u32, (h * k).round().max(1.0) as u32)
    }
}

enum Order {
    /// A command for mpv, as it is.
    Tell(Value),
    /// Send frames of this size from now on.
    Resize(u32, u32),
}

/// What mpv last told us.
#[derive(Clone, Default, Debug)]
pub struct Status {
    pub time: f64,
    /// 0 when unknown (a live stream).
    pub duration: f64,
    pub paused: bool,
    pub ended: bool,
    pub muted: bool,
    pub volume: f64,
    /// Why it stopped, once it has.
    pub failed: Option<String>,
}

struct Frame {
    w: u32,
    h: u32,
    base64: Vec<u8>,
}

#[derive(Default)]
struct State {
    frame: Option<Arc<Frame>>,
    fresh: bool,
    view: Option<View>,
    /// Counts views, so output made for an older one is not shown.
    turn: u64,
    ready: Option<(u64, Vec<u8>)>,
    status: Status,
    old_mpv: bool,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Player {
    pub place: Place,
    /// The box it was started in, to go back to from the full page.
    pub node: Option<NodeId>,
    child: Child,
    #[cfg(windows)]
    _job: Option<job::Job>,
    shared: Arc<Shared>,
    commands: mpsc::Sender<Order>,
    asked: (u32, u32),
    shown: VecDeque<Instant>,
    pub started: bool,
    /// Two pictures that take turns, so that one is always whole on screen.
    pub kitty_ids: [u32; 2],
}

impl Player {
    /// Start mpv on `url`. The first frame arrives later.
    pub fn start(url: &Url, referrer: &Url, place: Place, view: View, kitty_ids: [u32; 2]) -> Result<Player, String> {
        if (is_embed(url) || (url == referrer && !is_file(url))) && !on_path("yt-dlp") {
            return Err(format!("Videos from this site need yt-dlp. {}", install_hint()));
        }
        let endpoint = Endpoint::new().map_err(|e| format!("Could not start the video: {e}"))?;
        let (w, h) = view.frame_size(false);
        // Streams much taller than the box only cost memory and decoding time.
        let tall = [360, 480, 720, 1080].into_iter().find(|t| *t >= h).unwrap_or(1080);
        let mut cmd = Command::new(mpv_program());
        cmd.args(["--no-config", "--no-terminal", "--idle=yes", "--keep-open=yes", "--force-window=no"])
            .args(["--osc=no", "--osd-level=0", "--input-default-bindings=no", "--audio-display=no"])
            .args(["--vo=kitty", "--vo-kitty-alt-screen=no", "--vo-kitty-config-clear=no", "--vo-kitty-use-shm=no"])
            .args(["--vo-kitty-cols=1", "--vo-kitty-rows=1", "--vo-kitty-left=1", "--vo-kitty-top=1"])
            .args(["--sws-scaler=bilinear", "--sws-fast=yes", "--vd-lavc-threads=2"])
            .args(["--demuxer-max-bytes=24MiB", "--demuxer-max-back-bytes=8MiB"])
            .arg(format!("--vo-kitty-width={w}"))
            .arg(format!("--vo-kitty-height={h}"))
            .arg(format!(
                "--ytdl-format=bv*[height<={tall}][fps<=30][vcodec!^=av01]+ba/bv*[height<={tall}]+ba/b[height<={tall}]/bv*+ba/b"
            ))
            .arg(format!("--input-ipc-server={}", endpoint.name()))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if matches!(referrer.scheme(), "http" | "https") {
            let mut r = referrer.clone();
            r.set_fragment(None);
            let _ = r.set_username("");
            let _ = r.set_password(None);
            cmd.arg(format!("--referrer={r}"));
        }
        detach(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("Playing videos needs mpv. {}", install_hint()),
            _ => format!("Could not start mpv: {e}"),
        })?;
        #[cfg(windows)]
        let job = job::Job::holding(&child);

        let shared = Arc::new(Shared::default());
        shared.lock().view = Some(view);
        let out = child.stdout.take().expect("stdout is piped");
        let s = shared.clone();
        std::thread::spawn(move || read_frames(BufReader::with_capacity(1 << 18, out), &s));
        let s = shared.clone();
        std::thread::spawn(move || draw_frames(&s, kitty_ids));
        let (commands, rx) = mpsc::channel();
        let s = shared.clone();
        let url = url.to_string();
        std::thread::spawn(move || {
            let end = control(endpoint, &url, &rx, &s);
            s.lock().status.failed.get_or_insert(end);
        });
        Ok(Player {
            place,
            node: match place {
                Place::Node(id) => Some(id),
                Place::Full => None,
            },
            child,
            #[cfg(windows)]
            _job: job,
            shared,
            commands,
            asked: (w, h),
            shown: VecDeque::new(),
            started: false,
            kitty_ids,
        })
    }

    /// Tell the player where the video is now (None: nowhere on screen).
    pub fn set_view(&mut self, view: Option<View>) {
        let mut st = self.shared.lock();
        if st.view == view {
            return;
        }
        let old = st.old_mpv;
        let size = view.as_ref().map(|v| v.frame_size(old));
        st.view = view;
        st.turn += 1;
        st.ready = None;
        drop(st);
        self.shared.changed.notify_all();
        if let Some((w, h)) = size.filter(|s| *s != self.asked) {
            self.asked = (w, h);
            let _ = self.commands.send(Order::Resize(w, h));
        }
    }

    pub fn is_shown(&self) -> bool {
        self.shared.lock().view.is_some()
    }

    /// The next frame as terminal output, if one is waiting.
    pub fn take_frame(&mut self) -> Option<Vec<u8>> {
        let mut st = self.shared.lock();
        let (turn, out) = st.ready.take()?;
        let current = turn == st.turn;
        drop(st);
        self.shared.changed.notify_all();
        if !current {
            return None;
        }
        self.started = true;
        self.shown.push_back(Instant::now());
        Some(out)
    }

    /// Frames shown in the last second.
    pub fn fps(&mut self) -> usize {
        while self.shown.front().is_some_and(|t| t.elapsed() > Duration::from_secs(1)) {
            self.shown.pop_front();
        }
        self.shown.len()
    }

    pub fn status(&self) -> Status {
        self.shared.lock().status.clone()
    }

    fn send(&self, command: Value) {
        let _ = self.commands.send(Order::Tell(command));
    }

    pub fn toggle_pause(&self) {
        if self.status().ended {
            self.send(json!(["seek", 0, "absolute"]));
            self.send(json!(["set_property", "pause", false]));
        } else {
            self.send(json!(["cycle", "pause"]));
        }
    }

    pub fn seek(&self, seconds: i32) {
        self.send(json!(["seek", seconds, "relative"]));
    }

    pub fn toggle_mute(&self) {
        self.send(json!(["cycle", "mute"]));
    }

    pub fn change_volume(&self, by: i32) {
        self.send(json!(["add", "volume", by]));
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.changed.notify_all();
        // mpv leads its own process group, so this takes a running yt-dlp along.
        #[cfg(unix)]
        if let Some(pid) = rustix::process::Pid::from_raw(self.child.id() as i32) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Keep mpv away from our terminal, and make sure it ends when we do.
#[cfg(unix)]
fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: both are plain system calls, which are allowed between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            rustix::process::setsid()?;
            #[cfg(target_os = "linux")]
            rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL))?;
            Ok(())
        });
    }
}

#[cfg(windows)]
fn detach(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

/// A job object: Windows ends every process in it when we go away.
#[cfg(windows)]
mod job {
    use std::os::windows::io::AsRawHandle;
    use winapi::um::handleapi::CloseHandle;
    use winapi::um::jobapi2::{AssignProcessToJobObject, CreateJobObjectW, SetInformationJobObject};
    use winapi::um::winnt::{
        HANDLE, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    };

    pub struct Job(HANDLE);

    impl Job {
        pub fn holding(child: &std::process::Child) -> Option<Job> {
            // SAFETY: the handles are ours and live, and `info` is the type this call expects.
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if handle.is_null() {
                    return None;
                }
                let job = Job(handle);
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let size = std::mem::size_of_val(&info) as u32;
                let ok = SetInformationJobObject(handle, JobObjectExtendedLimitInformation, (&raw mut info).cast(), size) != 0
                    && AssignProcessToJobObject(handle, child.as_raw_handle().cast()) != 0;
                ok.then_some(job)
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: closed once, here.
            unsafe { CloseHandle(self.0) };
        }
    }
}

// ---- Talking to mpv ----

#[cfg(unix)]
type Pipe = std::os::unix::net::UnixStream;
#[cfg(windows)]
type Pipe = std::fs::File;

/// The name mpv listens on. Whoever can open it controls mpv, so on Unix it sits
/// in a directory only we can enter (Windows pipes are per user already).
struct Endpoint(std::path::PathBuf);

impl Endpoint {
    fn new() -> std::io::Result<Endpoint> {
        use std::hash::{BuildHasher, Hasher};
        let nonce = std::collections::hash_map::RandomState::new().build_hasher().finish();
        let name = format!("candyfloss-{}-{nonce:016x}", std::process::id());
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let dir = std::env::temp_dir().join(name);
            std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
            Ok(Endpoint(dir.join("mpv")))
        }
        #[cfg(windows)]
        Ok(Endpoint(format!(r"\\.\pipe\{name}").into()))
    }

    fn name(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }

    fn open(&self) -> std::io::Result<Pipe> {
        #[cfg(unix)]
        return Pipe::connect(&self.0);
        #[cfg(windows)]
        return std::fs::OpenOptions::new().read(true).write(true).open(&self.0);
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(&self.0);
            if let Some(dir) = self.0.parent() {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }
}

fn size_commands(w: u32, h: u32) -> [Value; 2] {
    [json!(["set_property", "options/vo-kitty-width", w]), json!(["set_property", "options/vo-kitty-height", h])]
}

/// Whether a version such as `mpv 0.37.0` or `mpv v0.41.0-12-gabc` is before 0.40.
fn is_old(version: &str) -> bool {
    let v = version.trim_start_matches("mpv").trim_start().trim_start_matches('v');
    let mut n = v.split(['.', '-']).map(|n| n.parse::<u32>().ok());
    matches!((n.next(), n.next()), (Some(Some(0)), Some(Some(minor))) if minor < 40)
}

/// Load the video, pass commands on and keep the status fresh until mpv ends.
/// Returns why it ended.
fn control(endpoint: Endpoint, url: &str, commands: &mpsc::Receiver<Order>, shared: &Shared) -> String {
    let lost = || "mpv stopped".to_string();
    let since = Instant::now();
    let pipe = loop {
        match endpoint.open() {
            Ok(p) => break p,
            Err(_) if shared.lock().closed => return lost(),
            Err(e) if since.elapsed() > Duration::from_secs(15) => return format!("mpv did not answer: {e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(30)),
        }
    };
    // Connected, so its name is not needed any more.
    drop(endpoint);
    let mut mpv = Mpv { pipe: BufReader::new(pipe), id: 0, log: String::new(), failed: None };
    let _ = mpv.ask(json!(["request_log_messages", "error"]));
    if mpv.ask(json!(["get_property", "mpv-version"])).is_ok_and(|v| v.as_str().is_some_and(is_old)) {
        let size = {
            let mut st = shared.lock();
            st.old_mpv = true;
            st.view.as_ref().map(|v| v.frame_size(true))
        };
        for c in size.into_iter().flat_map(|(w, h)| size_commands(w, h)) {
            let _ = mpv.ask(c);
        }
    }
    if mpv.ask(json!(["loadfile", url])).is_err() {
        return lost();
    }
    loop {
        let mut st = Status::default();
        let mut num = |name: &str| mpv.ask(json!(["get_property", name])).map(|v| v.as_f64().unwrap_or(0.0));
        let numbers = (|| Ok::<_, std::io::Error>((num("time-pos")?, num("duration")?, num("volume")?)))();
        let Ok((time, duration, volume)) = numbers else { return mpv.failed.unwrap_or_else(lost) };
        (st.time, st.duration, st.volume) = (time, duration, volume);
        let mut flag = |name: &str| mpv.ask(json!(["get_property", name])).is_ok_and(|v| v == true);
        (st.paused, st.ended, st.muted) = (flag("pause"), flag("eof-reached"), flag("mute"));
        if let Some(why) = mpv.failed.take() {
            return why;
        }
        {
            let mut s = shared.lock();
            if s.closed {
                return lost();
            }
            s.status = st;
        }
        // Sleep until the next look, or until there is something to pass on.
        match commands.recv_timeout(Duration::from_millis(250)) {
            Ok(c) => {
                for c in std::iter::once(c).chain(std::iter::from_fn(|| commands.try_recv().ok())) {
                    let done = match c {
                        Order::Tell(c) => mpv.ask(c).map(|_| ()),
                        Order::Resize(w, h) => mpv.resize(w, h),
                    };
                    if done.is_err() {
                        return lost();
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return lost(),
        }
    }
}

struct Mpv {
    pipe: BufReader<Pipe>,
    id: u64,
    log: String,
    failed: Option<String>,
}

impl Mpv {
    /// mpv reads its output size when it opens the output, which switching the
    /// video track off and on makes it do. That needs a short seek, so a stream
    /// that cannot seek keeps its size and we scale the frames ourselves.
    fn resize(&mut self, w: u32, h: u32) -> std::io::Result<()> {
        let seekable = self.ask(json!(["get_property", "seekable"]))? == true
            && self.ask(json!(["get_property", "partially-seekable"]))? != true;
        if seekable {
            self.ask(json!(["set_property", "vid", "no"]))?;
            for c in size_commands(w, h) {
                self.ask(c)?;
            }
            self.ask(json!(["set_property", "vid", "auto"]))?;
        }
        Ok(())
    }

    /// Send one command and wait for its answer (null when mpv refused it).
    /// Reading only while an answer is due matters on Windows, where a waiting
    /// read on a pipe would block writing to it.
    fn ask(&mut self, command: Value) -> std::io::Result<Value> {
        self.id += 1;
        let line = format!("{}\n", json!({ "command": command, "request_id": self.id }));
        self.pipe.get_mut().write_all(line.as_bytes())?;
        loop {
            let mut line = String::new();
            if self.pipe.read_line(&mut line)? == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            let Ok(mut v) = serde_json::from_str::<Value>(&line) else { continue };
            match v["event"].as_str() {
                Some("log-message") => {
                    let text = v["text"].as_str().unwrap_or("").trim();
                    // yt-dlp's own words say more than what mpv makes of them later.
                    if self.log.is_empty() || (text.contains("ERROR:") && !self.log.contains("ERROR:")) {
                        self.log = text.to_string();
                    }
                }
                Some("end-file") if v["reason"] == "error" => {
                    let why = if self.log.is_empty() { v["file_error"].as_str().unwrap_or("unknown error") } else { &self.log };
                    self.failed = Some(format!("Could not play this video: {}", explain(why)));
                }
                None if v["request_id"] == self.id => return Ok(v["data"].take()),
                _ => {}
            }
        }
    }
}

/// yt-dlp's messages, without the parts written for its own command line.
fn explain(log: &str) -> String {
    let s = log.trim_start_matches("youtube-dl failed:").trim_start_matches("ERROR:").trim();
    let s = s.split(". Use --").next().unwrap_or(s);
    s.chars().filter(|c| !c.is_control()).take(200).collect()
}

// ---- Frames ----

/// Collect frames from mpv's Kitty output: `ESC _ G keys ; base64 ESC \` pieces.
fn read_frames(mut out: impl BufRead, shared: &Shared) {
    let mut piece = Vec::new();
    let (mut size, mut data) = ((0, 0), Vec::new());
    loop {
        piece.clear();
        match out.read_until(0x1b, &mut piece) {
            Ok(n) if n > 0 => {}
            _ => return,
        }
        let Some(body) = piece.strip_prefix(b"_G") else { continue };
        let body = body.strip_suffix(b"\x1b").unwrap_or(body);
        let Some(semi) = body.iter().position(|b| *b == b';') else { continue };
        let keys = std::str::from_utf8(&body[..semi]).unwrap_or("");
        let key = |k: &str| keys.split(',').find_map(|kv| kv.strip_prefix(k)?.strip_prefix('='));
        if key("a") == Some("T") {
            let num = |k| key(k).and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
            size = (num("s"), num("v"));
            data.clear();
        } else if key("a").is_some() {
            continue;
        }
        data.extend_from_slice(&body[semi + 1..]);
        // mpv 0.40 sends the string's closing zero too, and no version marks the
        // end of a frame that fits in one piece, so go by the length.
        while data.last() == Some(&0) {
            data.pop();
        }
        let want = size.0 as usize * size.1 as usize * 4;
        if want > 0 && data.len() >= want {
            if data.len() == want {
                let frame = Frame { w: size.0, h: size.1, base64: std::mem::take(&mut data) };
                let mut st = shared.lock();
                if st.closed {
                    return;
                }
                st.frame = Some(Arc::new(frame));
                st.fresh = true;
                drop(st);
                shared.changed.notify_all();
            }
            data.clear();
            size = (0, 0);
        }
    }
}

/// Turn the newest frame into terminal output whenever the last one was taken.
fn draw_frames(shared: &Shared, mut kitty_ids: [u32; 2]) {
    let mut drawn = u64::MAX;
    let mut palette = None;
    loop {
        let (frame, view, turn) = {
            let mut st = shared.lock();
            loop {
                if st.closed {
                    return;
                }
                if st.ready.is_none() && (st.fresh || st.turn != drawn) {
                    if let (Some(f), Some(v)) = (st.frame.clone(), st.view.clone()) {
                        st.fresh = false;
                        break (f, v, st.turn);
                    }
                }
                st = shared.changed.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };
        let mut s = Vec::new();
        let frame = fit(frame, &view);
        match view.protocol {
            Protocol::Kitty => {
                kitty(&mut s, &frame, &view, kitty_ids);
                kitty_ids.reverse();
            }
            Protocol::Sixel => sixel(&mut s, &decode(&frame), &view, &mut palette),
            Protocol::Blocks => blocks(&mut s, &decode(&frame), &view),
        }
        drawn = turn;
        let mut st = shared.lock();
        if st.turn == turn {
            st.ready = Some((turn, s));
        }
    }
}

/// Add black bars where the frame has another shape than the box. Some versions of
/// mpv send them, others send the picture alone.
fn fit(f: Arc<Frame>, view: &View) -> Arc<Frame> {
    let (bw, bh) = match view.protocol {
        Protocol::Blocks => (view.cols as u64, view.rows as u64 * 2),
        _ => (view.cols as u64 * view.cell.0 as u64, view.rows as u64 * view.cell.1 as u64),
    };
    let (fw, fh) = (f.w as u64, f.h as u64);
    let (w, h) = if fw * bh > fh * bw { (fw, fw * bh / bw) } else { (fh * bw / bh, fh) };
    if w <= fw + 1 && h <= fh + 1 {
        return f;
    }
    // Three bytes of a pixel are four characters, so bars can go in as text.
    const PX: usize = 4;
    let (w, h, fw, fh) = (w as usize, h as usize, fw as usize, fh as usize);
    let (left, top) = ((w - fw) / 2, (h - fh) / 2);
    let mut base64 = vec![b'A'; w * h * PX];
    for (y, row) in f.base64.chunks_exact(fw * PX).enumerate() {
        let at = ((top + y) * w + left) * PX;
        base64[at..at + row.len()].copy_from_slice(row);
    }
    Arc::new(Frame { w: w as u32, h: h as u32, base64 })
}

fn decode(f: &Frame) -> RgbImage {
    const fn table() -> [u8; 256] {
        let mut t = [0; 256];
        let mut i = 0;
        while i < 64 {
            let c = match i {
                0..26 => b'A' + i,
                26..52 => b'a' + i - 26,
                52..62 => b'0' + i - 52,
                62 => b'+',
                _ => b'/',
            };
            t[c as usize] = i;
            i += 1;
        }
        t
    }
    static VALUE: [u8; 256] = table();
    let mut px = Vec::with_capacity(f.base64.len() / 4 * 3);
    for q in f.base64.chunks_exact(4) {
        let n = q.iter().fold(0u32, |n, c| n << 6 | VALUE[*c as usize] as u32);
        px.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8]);
    }
    RgbImage::from_raw(f.w, f.h, px).expect("length was checked")
}

/// Show a frame as picture `id`, then take the one before it, `last`, away.
fn kitty(s: &mut Vec<u8>, f: &Frame, view: &View, [id, last]: [u32; 2]) {
    let mut chunks = f.base64.chunks(4096).peekable();
    let mut head = format!("a=t,i={id},f=24,s={},v={},q=2,", f.w, f.h);
    s.reserve(f.base64.len() + f.base64.len() / 200);
    while let Some(c) = chunks.next() {
        let _ = write!(s, "\x1b_G{head}m={};", chunks.peek().is_some() as u8);
        s.extend_from_slice(c);
        s.extend_from_slice(b"\x1b\\");
        head = "q=2,".into();
    }
    for (n, r) in view.rects.iter().enumerate() {
        // Which part of the picture these cells show.
        let x = |c: u16| c as u32 * f.w / view.cols as u32;
        let y = |c: u16| c as u32 * f.h / view.rows as u32;
        let (x0, y0) = (x(r.from.0), y(r.from.1));
        let (w, h) = (x(r.from.0 + r.size.0) - x0, y(r.from.1 + r.size.1) - y0);
        let _ = write!(
            s,
            "\x1b[{};{}H\x1b_Ga=p,i={id},p={},x={x0},y={y0},w={},h={},c={},r={},C=1,q=2\x1b\\",
            r.at.1 + 1,
            r.at.0 + 1,
            n + 1,
            w.max(1),
            h.max(1),
            r.size.0,
            r.size.1
        );
    }
    let _ = write!(s, "\x1b_Ga=d,d=I,i={last},q=2\x1b\\");
}

/// Two pixels per cell, for terminals without graphics.
fn blocks(s: &mut Vec<u8>, img: &RgbImage, view: &View) {
    let at = |col: u16, half: u32| {
        let x = (col as u32 * 2 + 1) * img.width() / (view.cols as u32 * 2);
        let y = (half * 2 + 1) * img.height() / (view.rows as u32 * 4);
        img.get_pixel(x.min(img.width() - 1), y.min(img.height() - 1)).0
    };
    for r in &view.rects {
        for y in 0..r.size.1 {
            let _ = write!(s, "\x1b[{};{}H", r.at.1 + y + 1, r.at.0 + 1);
            let mut last = None;
            for x in 0..r.size.0 {
                let row = (r.from.1 + y) as u32 * 2;
                let (t, b) = (at(r.from.0 + x, row), at(r.from.0 + x, row + 1));
                if last != Some((t, b)) {
                    let _ = write!(s, "\x1b[38;2;{};{};{};48;2;{};{};{}m", t[0], t[1], t[2], b[0], b[1], b[2]);
                    last = Some((t, b));
                }
                s.extend_from_slice("▀".as_bytes());
            }
        }
    }
    s.extend_from_slice(b"\x1b[0m");
}

/// 256 colours picked for a scene, with a table to look them up.
struct Palette {
    /// Which colours the scene had, as counts per 12-bit colour.
    scene: Vec<u32>,
    colors: Vec<[u8; 3]>,
    /// Nearest entry for each 15-bit colour.
    nearest: Vec<u8>,
}

fn bin15(c: [u8; 3]) -> usize {
    (c[0] as usize >> 3) << 10 | (c[1] as usize >> 3) << 5 | c[2] as usize >> 3
}

impl Palette {
    /// Keep the old palette while the picture has about the same colours: a new
    /// one every frame would cost time and make still areas flicker.
    fn update(slot: &mut Option<Palette>, img: &RgbImage) {
        let (w, h) = (img.width().div_ceil(4), img.height().div_ceil(4));
        let small = RgbImage::from_fn(w, h, |x, y| *img.get_pixel(x * 4, y * 4));
        let mut scene = vec![0u32; 1 << 12];
        for p in small.pixels() {
            scene[(p.0[0] as usize >> 4) << 8 | (p.0[1] as usize >> 4) << 4 | p.0[2] as usize >> 4] += 1;
        }
        if let Some(old) = slot {
            let moved: u32 = scene.iter().zip(&old.scene).map(|(a, b)| a.abs_diff(*b)).sum();
            // Twice the pixel count is a wholly different picture.
            if old.scene.iter().sum::<u32>() == w * h && moved < w * h / 2 {
                return;
            }
        }
        let colors = median_cut(&small);
        let mut nearest = vec![0u8; 1 << 15];
        each_part(&mut nearest, 1 << 10, |red, part| {
            for (i, slot) in part.iter_mut().enumerate() {
                let mid = [red as i32 * 8 + 4, (i as i32 >> 5) * 8 + 4, (i as i32 & 31) * 8 + 4];
                let far = |q: &[u8; 3]| (0..3).map(|k| (q[k] as i32 - mid[k]).pow(2)).sum::<i32>();
                *slot = colors.iter().enumerate().min_by_key(|(_, q)| far(q)).map_or(0, |(n, _)| n as u8);
            }
        });
        *slot = Some(Palette { scene, colors, nearest });
    }
}

/// Run `work` on every `size`-long part of `items`, spread over a few threads.
fn each_part<T: Send>(items: &mut [T], size: usize, work: impl Fn(usize, &mut [T]) + Sync) {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(4);
    let per = items.len().div_ceil(size).div_ceil(threads).max(1);
    std::thread::scope(|sc| {
        for (t, some) in items.chunks_mut(per * size).enumerate() {
            let work = &work;
            sc.spawn(move || some.chunks_mut(size).enumerate().for_each(|(i, p)| work(t * per + i, p)));
        }
    });
}

/// Offsets for ordered dithering. Unlike error diffusion they do not move from
/// frame to frame, so still areas stay still.
const BAYER: [[i32; 4]; 4] = [[-8, 0, -6, 2], [4, -4, 6, -2], [-5, 3, -7, 1], [7, -1, 5, -3]];

fn sixel(s: &mut Vec<u8>, img: &RgbImage, view: &View, palette: &mut Option<Palette>) {
    Palette::update(palette, img);
    let Some(pal) = palette else { return };
    let (cw, ch) = view.cell;
    let (box_w, box_h) = (view.cols as u32 * cw, view.rows as u32 * ch);
    let mut defs = String::new();
    for (i, c) in pal.colors.iter().enumerate() {
        let pct = |v: u8| (v as u32 * 100 + 127) / 255;
        let _ = std::fmt::Write::write_fmt(&mut defs, format_args!("#{i};2;{};{};{}", pct(c[0]), pct(c[1]), pct(c[2])));
    }
    for r in &view.rects {
        let (w, h) = (r.size.0 as u32 * cw, r.size.1 as u32 * ch);
        let (x0, y0) = (r.from.0 as u32 * cw, r.from.1 as u32 * ch);
        let from_x: Vec<usize> =
            (x0..x0 + w).map(|x| ((x * 2 + 1) * img.width() / (box_w * 2)) as usize * 3).collect();
        let stride = img.width() as usize * 3;
        let mut bands: Vec<Vec<u8>> = vec![Vec::new(); h.div_ceil(6) as usize];
        each_part(&mut bands, 1, |n, band| {
            let top = n as u32 * 6;
            let rows = (top..(top + 6).min(h)).map(|y| {
                let from_y = ((y0 + y) * 2 + 1) * img.height() / (box_h * 2);
                (y, &img.as_raw()[from_y as usize * stride..][..stride])
            });
            band[0] = sixel_band(rows, &from_x, &pal.nearest);
        });
        let _ = write!(s, "\x1b[{};{}H\x1bP0;1;0q\"1;1;{w};{h}", r.at.1 + 1, r.at.0 + 1);
        s.extend_from_slice(defs.as_bytes());
        for (n, b) in bands.iter().enumerate() {
            if n > 0 {
                s.push(b'-');
            }
            s.extend_from_slice(b);
        }
        s.extend_from_slice(b"\x1b\\");
    }
}

/// One band of six rows: a pass of six-bit columns for each colour in it.
fn sixel_band<'a>(rows: impl Iterator<Item = (u32, &'a [u8])>, from_x: &[usize], nearest: &[u8]) -> Vec<u8> {
    let w = from_x.len();
    let mut passes: Vec<(u8, usize, usize)> = Vec::new();
    let mut pass_of = [u16::MAX; 256];
    let mut bits: Vec<u8> = Vec::new();
    for (k, (y, row)) in rows.enumerate() {
        let dither = BAYER[y as usize & 3];
        for (x, from) in from_x.iter().enumerate() {
            let d = dither[x & 3];
            let c: [u8; 3] = std::array::from_fn(|i| (row[from + i] as i32 + d).clamp(0, 255) as u8);
            let color = nearest[bin15(c)];
            let mut pass = pass_of[color as usize];
            if pass == u16::MAX {
                pass = passes.len() as u16;
                pass_of[color as usize] = pass;
                passes.push((color, x, x));
                bits.resize(bits.len() + w, 0);
            }
            let p = &mut passes[pass as usize];
            (p.1, p.2) = (p.1.min(x), p.2.max(x));
            bits[pass as usize * w + x] |= 1 << k;
        }
    }
    let mut s = Vec::with_capacity(w * 8);
    let run = |s: &mut Vec<u8>, n: usize, ch: u8| {
        if n > 3 {
            let _ = write!(s, "!{n}");
            s.push(ch);
        } else {
            s.extend(std::iter::repeat_n(ch, n));
        }
    };
    for (n, (color, first, last)) in passes.iter().enumerate() {
        if n > 0 {
            s.push(b'$');
        }
        let _ = write!(s, "#{color}");
        run(&mut s, *first, b'?');
        for same in bits[n * w..][*first..=*last].chunk_by(|a, b| a == b) {
            run(&mut s, same.len(), 63 + same[0]);
        }
    }
    s
}

// ---- Which videos, and where they come from ----

/// The id of the YouTube video a link is for.
pub fn youtube_id(url: &Url) -> Option<String> {
    let host = url.host_str()?.trim_start_matches("www.").trim_start_matches("m.").trim_start_matches("music.");
    let mut path = url.path_segments()?;
    let id = match host {
        "youtu.be" => path.next()?.to_string(),
        "youtube.com" | "youtube-nocookie.com" => match path.next()? {
            "watch" => url.query_pairs().find(|(k, _)| k == "v")?.1.into_owned(),
            "embed" | "shorts" | "live" | "v" => path.next()?.to_string(),
            _ => return None,
        },
        _ => return None,
    };
    let ok = id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    ok.then_some(id)
}

/// An embedded player from a site yt-dlp knows.
pub fn is_embed(url: &Url) -> bool {
    youtube_id(url).is_some() || matches!(url.host_str(), Some("player.vimeo.com" | "geo.dailymotion.com" | "www.dailymotion.com"))
}

/// A link straight to a video file or stream.
pub fn is_file(url: &Url) -> bool {
    // "File:Clip.webm" on a wiki is a page about the file.
    if url.path().rsplit('/').next().is_some_and(|name| name.contains(':')) {
        return false;
    }
    let ext = url.path().rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "mp4" | "m4v" | "webm" | "mkv" | "mov" | "ogv" | "m3u8" | "mpd" | "avi")
}

/// mpv's Windows installer (the one winget uses) does not add it to the PATH.
fn mpv_program() -> std::path::PathBuf {
    if cfg!(windows) && !on_path("mpv") {
        let installed = ["ProgramFiles", "LOCALAPPDATA"].iter().filter_map(std::env::var_os).flat_map(|d| {
            let d = std::path::PathBuf::from(d);
            [d.join("MPV Player"), d.join("mpv"), d.join("Programs").join("mpv")]
        });
        if let Some(p) = installed.map(|d| d.join("mpv.exe")).find(|p| p.is_file()) {
            return p;
        }
    }
    "mpv".into()
}

fn on_path(name: &str) -> bool {
    let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(&name).is_file()))
}

fn install_hint() -> &'static str {
    if cfg!(windows) {
        "Run: winget install shinchiro.mpv yt-dlp.yt-dlp, then open a new terminal."
    } else {
        "Install the mpv and yt-dlp packages, then try again."
    }
}

/// `1:05` or `1:02:03`.
pub fn clock(seconds: f64) -> String {
    let t = seconds.max(0.0) as u64;
    let (h, m, s) = (t / 3600, t / 60 % 60, t % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(protocol: Protocol, cols: u16, rows: u16) -> View {
        let rects = vec![Rect { at: (0, 2), from: (0, 0), size: (cols, rows) }];
        View { protocol, cell: (10, 20), cols, rows, rects }
    }

    #[test]
    fn reads_frames_from_kitty_output() {
        // Two frames of 2x1 pixels, the first in two pieces, between other output.
        let out = b"noise\x1b[1;1H\x1b_Ga=d;\x1b\\\x1b_Ga=T,f=24,s=2,v=1,C=1,q=2,m=1;AQID\x1b\\\x1b_Gm=0;BAUG\x1b\\";
        let shared = Shared::default();
        read_frames(&out[..], &shared);
        let f = shared.lock().frame.take().unwrap();
        assert_eq!(decode(&f).into_raw(), [1, 2, 3, 4, 5, 6]);
        // As mpv 0.40 ends a frame, and one that fits in a single piece.
        read_frames(&b"\x1b_Ga=T,f=24,s=2,v=1,m=1;AQIDBAUG\x1b\\\x1b_Gm=0;\0\x1b\\"[..], &shared);
        assert_eq!(decode(&shared.lock().frame.take().unwrap()).into_raw(), [1, 2, 3, 4, 5, 6]);
        // One that was cut short is not a frame.
        read_frames(&b"\x1b_Ga=T,f=24,s=2,v=1,m=1;AQID\x1b\\\x1b_Gm=0;\x1b\\"[..], &shared);
        assert!(shared.lock().frame.is_none());
    }

    #[test]
    fn bars_keep_the_shape() {
        // A square picture in a box twice as wide as tall.
        let f = Arc::new(Frame { w: 4, h: 4, base64: b"////".repeat(16) });
        let img = decode(&fit(f, &view(Protocol::Sixel, 8, 2)));
        assert_eq!(img.dimensions(), (8, 4));
        for (x, _, p) in img.enumerate_pixels() {
            assert_eq!(p.0, if (2..6).contains(&x) { [255; 3] } else { [0; 3] });
        }
    }

    #[test]
    fn covered_cells_are_left_out() {
        let mut g = Grid::all_video(10, 5, "");
        g.cells[2 * 10 + 3].img = 0;
        let v = View::of(&g, 2, Protocol::Kitty, (10, 20)).unwrap();
        let mut seen = vec![0; 50];
        for r in &v.rects {
            assert_eq!(r.at, (r.from.0, r.from.1 + 2));
            for y in 0..r.size.1 {
                for x in 0..r.size.0 {
                    seen[((r.from.1 + y) * 10 + r.from.0 + x) as usize] += 1;
                }
            }
        }
        assert!(seen.iter().enumerate().all(|(i, n)| *n == (i != 23) as i32));
    }

    #[test]
    fn knows_old_versions() {
        for (v, old) in [("mpv 0.37.0", true), ("mpv v0.39.0-3-gabc", true), ("mpv v0.40.0", false), ("mpv 1.0", false), ("mpv abc123", false)] {
            assert_eq!(is_old(v), old, "{v}");
        }
    }

    #[test]
    fn finds_youtube_ids() {
        let id = |s: &str| youtube_id(&Url::parse(s).unwrap());
        for s in [
            "https://www.youtube.com/watch?list=x&v=aqz-KE-bpKQ&t=3",
            "https://youtu.be/aqz-KE-bpKQ?si=1",
            "https://m.youtube.com/shorts/aqz-KE-bpKQ",
            "https://www.youtube-nocookie.com/embed/aqz-KE-bpKQ",
        ] {
            assert_eq!(id(s).as_deref(), Some("aqz-KE-bpKQ"), "{s}");
        }
        assert_eq!(id("https://www.youtube.com/watch?v=a%22b"), None);
        assert_eq!(id("https://www.youtube.com/@BlenderFoundation"), None);
        assert_eq!(id("https://example.com/watch?v=aqz-KE-bpKQ"), None);
    }

    /// `cargo test --release sixel_speed -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn sixel_speed() {
        for (cols, rows) in [(64, 18), (96, 27), (120, 34)] {
            let v = view(Protocol::Sixel, cols, rows);
            let (w, h) = v.frame_size(false);
            let img = RgbImage::from_fn(w, h, |x, y| {
                image::Rgb([(x * 255 / w) as u8, (y * 255 / h) as u8, ((x * 7) ^ (y * 5)) as u8])
            });
            let (mut palette, mut s) = (None, Vec::new());
            sixel(&mut s, &img, &v, &mut palette);
            let t = Instant::now();
            for _ in 0..20 {
                s.clear();
                sixel(&mut s, &img, &v, &mut palette);
            }
            println!("{w}x{h}: {:?} and {} KB a frame", t.elapsed() / 20, s.len() / 1024);
        }
    }
}
