//! The terminal shell: tab bar, address bar, page view, status line, and the
//! mapping from terminal keys and mouse to the page.

use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use blitz_dom::Document;
use blitz_traits::events::{
    BlitzKeyEvent, BlitzPointerEvent, BlitzPointerId, MouseEventButton, MouseEventButtons, PointerCoords, PointerDetails, UiEvent, UiEventData,
};
use blitz_traits::time::Timestamp;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton, MouseEventKind,
};
use crossterm::{execute, queue};
use crossterm::terminal::{
    BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use blitz_traits::events::KeyState;
use keyboard_types::{Code, Key, Location, Modifiers, NamedKey};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use url::Url;

use crate::engine::{CELL_H, CELL_W, Engine, Page};
use crate::gfx::{Gfx, Protocol};
use crate::paint::{Grid, Rgb, VIDEO, paint};
use crate::video::{Place, Player, View, clock};

pub const HOME: &str = "about:home";
pub const HOME_HTML: &str = include_str!("home.html");

/// Rows taken by the tab bar and the address bar above the page, and the status line below.
const TOP: u16 = 2;
const BOTTOM: u16 = 1;

struct Tab {
    page: Option<Page>,
    history: Vec<String>,
    pos: usize,
    error: Option<String>,
    player: Option<Player>,
}

impl Tab {
    fn title(&self) -> String {
        if let Some(e) = &self.error {
            return format!("Error: {e}");
        }
        self.page.as_ref().map(|p| p.title.clone()).unwrap_or_else(|| "New tab".into())
    }
    fn url(&self) -> String {
        self.history.get(self.pos).cloned().unwrap_or_default()
    }
}

enum Mode {
    Browse,
    Address { buf: String, cursor: usize },
}

struct App<'r> {
    rt: &'r tokio::runtime::Runtime,
    engine: Engine,
    gfx: Gfx,
    tabs: Vec<Tab>,
    cur: usize,
    mode: Mode,
    cols: u16,
    rows: u16,
    status: String,
    hover: u64,
    clock: Instant,
    last_grid: Option<Grid>,
    /// The player's part of the status line, as last drawn.
    video_line: String,
    quit: bool,
    dirty: bool,
}

pub fn parse_input(s: &str) -> Url {
    let s = s.trim();
    if s == HOME || s.is_empty() {
        return Url::parse(HOME).unwrap();
    }
    if let Ok(u) = Url::parse(s) {
        if matches!(u.scheme(), "http" | "https" | "file" | "about" | "data") {
            return u;
        }
    }
    if !s.contains(' ') && (s.contains('.') || s.starts_with("localhost")) {
        if let Ok(u) = Url::parse(&format!("https://{s}")) {
            return u;
        }
    }
    // Bing's results work without JavaScript (DuckDuckGo refuses non-browser TLS clients).
    let mut u = Url::parse("https://www.bing.com/search").unwrap();
    u.query_pairs_mut().append_pair("q", s);
    u
}

pub fn run(rt: &tokio::runtime::Runtime, urls: Vec<String>, images: Option<Protocol>) -> std::io::Result<()> {
    let mut stdout = std::io::stdout();
    enable_raw_mode()?;
    execute!(stdout, EnterAlternateScreen)?;
    // Before mouse reports are on, so that they cannot mix with the answers.
    let gfx = Gfx::detect(images);
    execute!(stdout, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut term = Terminal::new(backend)?;
    let size = term.size()?;

    // Restore the terminal even if we panic.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(std::io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
        hook(info);
    }));

    let mut app = App {
        rt,
        engine: Engine::new(),
        gfx,
        tabs: Vec::new(),
        cur: 0,
        mode: Mode::Browse,
        cols: size.width,
        rows: size.height,
        status: String::new(),
        hover: 0,
        clock: Instant::now(),
        last_grid: None,
        video_line: String::new(),
        quit: false,
        dirty: true,
    };
    let urls = if urls.is_empty() { vec![HOME.to_string()] } else { urls };
    for u in &urls {
        app.new_tab(u, &mut term);
    }
    app.cur = 0;

    let res = app.event_loop(&mut term);

    app.tabs.clear();
    app.gfx.clear(term.backend_mut())?;
    disable_raw_mode()?;
    execute!(term.backend_mut(), LeaveAlternateScreen, DisableMouseCapture)?;
    term.show_cursor()?;
    res
}

type Term = Terminal<CrosstermBackend<std::io::Stdout>>;

impl App<'_> {
    fn page_rows(&self) -> u16 {
        self.rows.saturating_sub(TOP + BOTTOM).max(1)
    }

    fn tab(&mut self) -> &mut Tab {
        &mut self.tabs[self.cur]
    }

    fn new_tab(&mut self, url: &str, term: &mut Term) {
        self.tabs.push(Tab { page: None, history: Vec::new(), pos: 0, error: None, player: None });
        self.cur = self.tabs.len() - 1;
        self.navigate(Engine::get_request(parse_input(url)), true, term);
    }

    fn close_tab(&mut self, i: usize) {
        if self.tabs.len() == 1 {
            self.quit = true;
            return;
        }
        self.stop_video(i);
        self.tabs.remove(i);
        if self.cur >= self.tabs.len() {
            self.cur = self.tabs.len() - 1;
        }
        self.dirty = true;
    }

    /// Load a request into the current tab. `push` adds it to history.
    fn navigate(&mut self, req: blitz_traits::net::Request, push: bool, term: &mut Term) {
        let target = req.url.to_string();
        self.status = format!("Loading {target} …");
        self.dirty = true;
        let _ = self.draw(term);

        let (cols, rows) = (self.cols, self.page_rows());
        let result = if target == HOME {
            Ok((Url::parse(HOME).unwrap(), HOME_HTML.to_string()))
        } else if let Some(page) = self.engine.video_page(self.rt, &req.url) {
            Ok(page)
        } else {
            self.engine.fetch(self.rt, req)
        };
        self.stop_video(self.cur);
        let tab = &mut self.tabs[self.cur];
        match result {
            Ok((url, html)) => {
                let page = self.engine.build(&html, url.clone(), cols, rows);
                tab.page = Some(page);
                tab.error = None;
                if push {
                    tab.history.truncate(if tab.history.is_empty() { 0 } else { tab.pos + 1 });
                    tab.history.push(url.to_string());
                    tab.pos = tab.history.len() - 1;
                } else if let Some(h) = tab.history.get_mut(tab.pos) {
                    *h = url.to_string();
                }
                self.status.clear();
            }
            Err(e) => {
                if push {
                    tab.history.truncate(if tab.history.is_empty() { 0 } else { tab.pos + 1 });
                    tab.history.push(target.clone());
                    tab.pos = tab.history.len() - 1;
                }
                tab.page = None;
                tab.error = Some(e.clone());
                self.status = format!("Could not load {target}: {e}");
            }
        }
        self.hover = 0;
        self.dirty = true;
    }

    fn go_history(&mut self, delta: isize, term: &mut Term) {
        let tab = self.tab();
        let np = tab.pos as isize + delta;
        if np < 0 || np as usize >= tab.history.len() {
            return;
        }
        tab.pos = np as usize;
        let url = tab.history[tab.pos].clone();
        self.navigate(Engine::get_request(Url::parse(&url).unwrap()), false, term);
    }

    fn reload(&mut self, term: &mut Term) {
        let url = self.tab().url();
        if let Ok(u) = Url::parse(&url) {
            self.navigate(Engine::get_request(u), false, term);
        }
    }

    fn scroll_by(&mut self, rows: i32) {
        let page_rows = self.page_rows() as i32;
        if let Some(page) = self.tabs[self.cur].page.as_mut() {
            let max = (page.height_rows() - page_rows).max(0) as f64 * CELL_H as f64;
            let cur = page.doc.viewport_scroll();
            let y = (cur.y + rows as f64 * CELL_H as f64).clamp(0.0, max);
            page.doc.set_viewport_scroll(blitz_dom::Point { x: 0.0, y });
            self.dirty = true;
        }
    }

    fn scroll_to(&mut self, top: bool) {
        self.scroll_by(if top { -1_000_000 } else { 1_000_000 });
    }

    /// Play a video of the current page. Only one plays at a time.
    fn play(&mut self, place: Place) {
        for i in 0..self.tabs.len() {
            self.stop_video(i);
        }
        self.dirty = true;
        let Some(page) = self.tabs[self.cur].page.as_ref() else { return };
        let url = match place {
            Place::Node(id) => page.video_url(id),
            Place::Full => page.url.clone(),
        };
        if !matches!(url.scheme(), "http" | "https" | "file") {
            return self.status = "There is no video on this page".into();
        }
        let grid = self.video_grid(Some(place));
        let Some(view) = grid.and_then(|g| View::of(&g, TOP, self.gfx.protocol(), self.gfx.cell())) else { return };
        let page_url = page.url.clone();
        let ids = [self.gfx.new_id(), self.gfx.new_id()];
        match Player::start(&url, &page_url, place, view, ids) {
            Ok(p) => {
                self.tabs[self.cur].player = Some(p);
                self.status.clear();
            }
            Err(e) => self.status = e,
        }
    }

    /// The `v` key: play the video in view, else the first one, else ask yt-dlp
    /// whether it knows a video at this address.
    fn play_page(&mut self) {
        let rows = self.page_rows() as i32;
        let Some(page) = self.tabs[self.cur].page.as_ref() else { return };
        let top = (page.doc.viewport_scroll().y / CELL_H as f64) as i32;
        // As in `paint`, tiny boxes are not videos to look at.
        let videos: Vec<_> = page
            .videos()
            .into_iter()
            .filter_map(|id| Some((id, page.rows_of(id)?)))
            .filter(|(_, (_, h))| *h >= 3)
            .collect();
        let in_view = videos.iter().find(|(_, (y, h))| *y < top + rows && y + h > top);
        match in_view.or(videos.first()).copied() {
            Some((id, (y, h))) => {
                if y < top || y + h > top + rows {
                    self.scroll_by(y - top - ((rows - h) / 2).max(0));
                }
                self.play(Place::Node(id));
            }
            None => self.play(Place::Full),
        }
    }

    fn stop_video(&mut self, tab: usize) {
        if let Some(p) = self.tabs[tab].player.take() {
            self.gfx.forget(p.kitty_ids);
            self.dirty = true;
        }
    }

    fn toggle_full(&mut self) {
        if let Some(p) = self.tabs[self.cur].player.as_mut() {
            p.place = match (p.place, p.node) {
                (Place::Full, Some(id)) => Place::Node(id),
                _ => Place::Full,
            };
            self.dirty = true;
        }
    }

    /// Keys for the playing video. False when the key is not one of them.
    fn video_key(&mut self, k: KeyEvent) -> bool {
        if k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return false;
        }
        let Some(p) = &self.tabs[self.cur].player else { return false };
        match k.code {
            KeyCode::Char(' ') => p.toggle_pause(),
            KeyCode::Left => p.seek(-5),
            KeyCode::Right => p.seek(5),
            KeyCode::Char('9') => p.change_volume(-5),
            KeyCode::Char('0') => p.change_volume(5),
            KeyCode::Char('m') => p.toggle_mute(),
            KeyCode::Char('f') => self.toggle_full(),
            KeyCode::Char('s') | KeyCode::Esc => self.stop_video(self.cur),
            _ => return false,
        }
        true
    }

    /// Show the next video frame and notice changes in the player.
    fn tick_video(&mut self, term: &mut Term) -> std::io::Result<()> {
        // A video in another tab can end too, but its line is not on screen.
        let Some(p) = self.tabs[self.cur].player.as_mut() else {
            if !self.video_line.is_empty() {
                self.video_line.clear();
                self.dirty = true;
            }
            return Ok(());
        };
        if let Some(why) = p.status().failed {
            self.stop_video(self.cur);
            self.status = why;
            return Ok(());
        }
        let first = !p.started;
        if let Some(frame) = p.take_frame() {
            if first {
                // Take the loading text away; the frame then goes over it.
                self.draw(term)?;
            }
            let out = term.backend_mut();
            queue!(out, BeginSynchronizedUpdate)?;
            out.write_all(b"\x1b7")?;
            out.write_all(&frame)?;
            out.write_all(b"\x1b8")?;
            execute!(out, EndSynchronizedUpdate)?;
        }
        let line = self.video_status();
        if line != self.video_line {
            self.video_line = line;
            self.dirty = true;
        }
        Ok(())
    }

    fn video_status(&mut self) -> String {
        let Some(p) = self.tabs[self.cur].player.as_mut() else { return String::new() };
        let fps = p.fps();
        let st = p.status();
        if !p.started {
            return "Loading the video …   s stop".into();
        }
        let icon = if st.ended { "■" } else if st.paused { "Ⅱ" } else { "▶" };
        let length = if st.duration > 0.0 { format!(" / {}", clock(st.duration)) } else { String::new() };
        let sound = if st.muted { "muted".into() } else { format!("vol {}", st.volume.round()) };
        let rate = if st.ended || st.paused { String::new() } else { format!("  {fps} fps") };
        format!(
            "{icon} {}{length}  {sound}{rate}   Space pause  ←/→ seek  9/0 volume  m mute  f full page  s stop",
            clock(st.time)
        )
    }

    /// The page grid with the player in it.
    fn video_grid(&self, place: Option<Place>) -> Option<Grid> {
        let tab = &self.tabs[self.cur];
        let page = tab.page.as_ref()?;
        let loading = if tab.player.as_ref().is_some_and(|p| p.started) { "" } else { "Loading …" };
        let rows = self.page_rows();
        Some(match place {
            Some(Place::Full) => Grid::all_video(self.cols, rows, loading),
            Some(Place::Node(id)) => paint(&page.doc, self.cols, rows, page.painted_videos(Some(id), loading)),
            None => paint(&page.doc, self.cols, rows, page.painted_videos(None, "")),
        })
    }

    fn event_loop(&mut self, term: &mut Term) -> std::io::Result<()> {
        while !self.quit {
            // Blitz asked to navigate (link click, form submit).
            while let Ok(nav) = self.engine.nav_rx.try_recv() {
                let req = Engine::nav_request(nav);
                self.navigate(req, true, term);
            }
            // Late resources (images, fonts) for the visible tab.
            if let Some(p) = self.tabs[self.cur].page.as_mut() {
                if p.poll() {
                    self.dirty = true;
                }
            }
            if self.dirty {
                self.draw(term)?;
                self.dirty = false;
            }
            self.tick_video(term)?;
            if self.dirty {
                continue;
            }
            // Frames wait for us while a video plays, so look often then.
            let wait = if self.tabs[self.cur].player.is_some() { 4 } else { 50 };
            if event::poll(Duration::from_millis(wait))? {
                match event::read()? {
                    Event::Key(k) if k.kind != KeyEventKind::Release => self.on_key(k, term),
                    Event::Mouse(m) => self.on_mouse(m, term),
                    Event::Resize(w, h) => {
                        self.cols = w;
                        self.rows = h;
                        self.gfx.resized(term.backend_mut())?;
                        let rows = self.page_rows();
                        for t in &mut self.tabs {
                            if let Some(p) = t.page.as_mut() {
                                p.resize(w, rows);
                            }
                        }
                        self.dirty = true;
                    }
                    Event::Paste(s) => {
                        if let Mode::Address { buf, cursor } = &mut self.mode {
                            buf.insert_str(*cursor, &s);
                            *cursor += s.len();
                            self.dirty = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn focused_input(&self) -> bool {
        self.tabs[self.cur].page.as_ref().is_some_and(|p| {
            p.doc
                .get_focussed_node_id()
                .and_then(|id| p.doc.get_node(id))
                .and_then(|n| n.element_data())
                .is_some_and(|e| e.text_input_data().is_some())
        })
    }

    fn on_key(&mut self, k: KeyEvent, term: &mut Term) {
        self.dirty = true;
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);

        if let Mode::Address { buf, cursor } = &mut self.mode {
            match k.code {
                KeyCode::Esc => self.mode = Mode::Browse,
                KeyCode::Enter => {
                    let input = buf.clone();
                    self.mode = Mode::Browse;
                    self.navigate(Engine::get_request(parse_input(&input)), true, term);
                }
                KeyCode::Backspace if *cursor > 0 => {
                    let prev = buf[..*cursor].char_indices().last().map(|(i, _)| i).unwrap_or(0);
                    buf.replace_range(prev..*cursor, "");
                    *cursor = prev;
                }
                KeyCode::Delete if *cursor < buf.len() => {
                    let next = buf[*cursor..].chars().next().map(|c| *cursor + c.len_utf8()).unwrap();
                    buf.replace_range(*cursor..next, "");
                }
                KeyCode::Left if *cursor > 0 => {
                    *cursor = buf[..*cursor].char_indices().last().map(|(i, _)| i).unwrap_or(0)
                }
                KeyCode::Right if *cursor < buf.len() => {
                    *cursor += buf[*cursor..].chars().next().map(|c| c.len_utf8()).unwrap_or(0)
                }
                KeyCode::Home => *cursor = 0,
                KeyCode::End => *cursor = buf.len(),
                KeyCode::Char('u') if ctrl => {
                    buf.clear();
                    *cursor = 0;
                }
                KeyCode::Char(c) if !ctrl => {
                    buf.insert(*cursor, c);
                    *cursor += c.len_utf8();
                }
                _ => {}
            }
            return;
        }

        // Shortcuts that work everywhere.
        match (k.code, ctrl, alt) {
            (KeyCode::Char('q'), true, _) => return self.quit = true,
            (KeyCode::Char('l'), true, _) | (KeyCode::F(6), _, _) => return self.open_address(),
            (KeyCode::Char('t'), true, _) => {
                self.new_tab(HOME, term);
                return self.open_address();
            }
            (KeyCode::Char('w'), true, _) => return self.close_tab(self.cur),
            (KeyCode::PageDown, true, _) | (KeyCode::Tab, true, _) => {
                self.cur = (self.cur + 1) % self.tabs.len();
                return;
            }
            (KeyCode::PageUp, true, _) | (KeyCode::BackTab, true, _) => {
                self.cur = (self.cur + self.tabs.len() - 1) % self.tabs.len();
                return;
            }
            (KeyCode::Char(c @ '1'..='9'), _, true) => {
                let i = (c as usize - '1' as usize).min(self.tabs.len() - 1);
                self.cur = i;
                return;
            }
            (KeyCode::Left, _, true) => return self.go_history(-1, term),
            (KeyCode::Right, _, true) => return self.go_history(1, term),
            (KeyCode::F(5), _, _) | (KeyCode::Char('r'), true, _) => return self.reload(term),
            _ => {}
        }

        if self.focused_input() {
            if k.code == KeyCode::Esc {
                if let Some(p) = self.tabs[self.cur].page.as_mut() {
                    p.doc.clear_focus();
                }
                return;
            }
            self.send_key(k);
            return;
        }

        if self.video_key(k) {
            return;
        }

        let page = self.page_rows() as i32;
        match k.code {
            KeyCode::Char('v') => self.play_page(),
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('o') | KeyCode::Char('g') if !ctrl => self.open_address(),
            KeyCode::Char('j') | KeyCode::Down => self.scroll_by(2),
            KeyCode::Char('k') | KeyCode::Up => self.scroll_by(-2),
            KeyCode::Char(' ') | KeyCode::PageDown => self.scroll_by(page - 2),
            KeyCode::Char('b') | KeyCode::PageUp => self.scroll_by(-(page - 2)),
            KeyCode::Home => self.scroll_to(true),
            KeyCode::End | KeyCode::Char('G') => self.scroll_to(false),
            KeyCode::Char('H') | KeyCode::Backspace => self.go_history(-1, term),
            KeyCode::Char('L') => self.go_history(1, term),
            KeyCode::Char('t') => {
                self.new_tab(HOME, term);
                self.open_address();
            }
            KeyCode::Char('x') => self.close_tab(self.cur),
            KeyCode::Tab => {
                if let Some(p) = self.tabs[self.cur].page.as_mut() {
                    p.doc.focus_next_node();
                }
            }
            KeyCode::Enter => self.send_key(k),
            _ => {}
        }
    }

    fn open_address(&mut self) {
        let mut buf = self.tabs[self.cur].url();
        if buf == HOME {
            buf.clear();
        }
        let cursor = buf.len();
        self.mode = Mode::Address { buf, cursor };
        self.dirty = true;
    }

    fn now(&self) -> Timestamp {
        Timestamp::from_duration(self.clock.elapsed())
    }

    fn send_key(&mut self, k: KeyEvent) {
        let (key, code, text) = match k.code {
            KeyCode::Char(c) => (Key::Character(c.to_string()), Code::Unidentified, Some(c.to_string())),
            KeyCode::Enter => (Key::Named(NamedKey::Enter), Code::Enter, Some("\r".to_string())),
            KeyCode::Backspace => (Key::Named(NamedKey::Backspace), Code::Backspace, None),
            KeyCode::Delete => (Key::Named(NamedKey::Delete), Code::Delete, None),
            KeyCode::Left => (Key::Named(NamedKey::ArrowLeft), Code::ArrowLeft, None),
            KeyCode::Right => (Key::Named(NamedKey::ArrowRight), Code::ArrowRight, None),
            KeyCode::Up => (Key::Named(NamedKey::ArrowUp), Code::ArrowUp, None),
            KeyCode::Down => (Key::Named(NamedKey::ArrowDown), Code::ArrowDown, None),
            KeyCode::Home => (Key::Named(NamedKey::Home), Code::Home, None),
            KeyCode::End => (Key::Named(NamedKey::End), Code::End, None),
            KeyCode::Tab => (Key::Named(NamedKey::Tab), Code::Tab, None),
            _ => return,
        };
        let mut mods = Modifiers::empty();
        if k.modifiers.contains(KeyModifiers::SHIFT) {
            mods |= Modifiers::SHIFT;
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) {
            mods |= Modifiers::CONTROL;
        }
        if k.modifiers.contains(KeyModifiers::ALT) {
            mods |= Modifiers::ALT;
        }
        let now = self.now();
        let Some(p) = self.tabs[self.cur].page.as_mut() else { return };
        for state in [KeyState::Pressed, KeyState::Released] {
            let ev = BlitzKeyEvent {
                key: key.clone(),
                code,
                modifiers: mods,
                location: Location::Standard,
                is_auto_repeating: false,
                is_composing: false,
                state,
                text: if state == KeyState::Pressed { text.clone().map(Into::into) } else { None },
            };
            let data = if state == KeyState::Pressed { UiEventData::KeyDown(ev) } else { UiEventData::KeyUp(ev) };
            p.doc.handle_ui_event(UiEvent::new(data, now));
        }
        p.doc.poll(None);
        crate::engine::resolve(&mut p.doc);
    }

    fn pointer(&self, p: &Page, col: u16, row: u16, button: MouseEventButton, pressed: bool) -> BlitzPointerEvent {
        let scroll = p.doc.viewport_scroll();
        let client_x = (col as f32 + 0.5) * CELL_W;
        // A cell is 16px tall and boxes rarely line up with it: probe a few heights
        // and aim at the deepest element under the cell.
        let top_y = row.saturating_sub(TOP) as f32 * CELL_H;
        let depth = |id: blitz_dom::NodeId| {
            let mut d = 0;
            let mut cur = p.doc.get_node(id).and_then(|n| n.parent);
            while let Some(pid) = cur {
                d += 1;
                cur = p.doc.get_node(pid).and_then(|n| n.parent);
            }
            d
        };
        let client_y = [8.0f32, 12.0, 4.0, 14.0, 2.0]
            .iter()
            .map(|dy| top_y + dy)
            .max_by_key(|y| {
                p.doc.hit(client_x, *y + scroll.y as f32).map(|h| depth(h.node_id)).unwrap_or(0)
            })
            .unwrap_or(top_y + 8.0);
        BlitzPointerEvent {
            id: BlitzPointerId::MOUSE,
            is_primary: true,
            coords: PointerCoords {
                page_x: client_x + scroll.x as f32,
                page_y: client_y + scroll.y as f32,
                screen_x: client_x,
                screen_y: client_y,
                client_x,
                client_y,
            },
            button,
            buttons: if pressed { MouseEventButton::Main.into() } else { MouseEventButtons::None },
            mods: Modifiers::empty(),
            details: PointerDetails::default(),
            element: Default::default(),
            active_pointers: Arc::default(),
        }
    }

    fn on_mouse(&mut self, m: crossterm::event::MouseEvent, term: &mut Term) {
        let (col, row) = (m.column, m.row);
        match m.kind {
            MouseEventKind::ScrollDown => self.scroll_by(3),
            MouseEventKind::ScrollUp => self.scroll_by(-3),
            MouseEventKind::Down(MouseButton::Left) => {
                self.dirty = true;
                if row == 0 {
                    return self.click_tab_bar(col, term);
                }
                if row == 1 {
                    return match col {
                        0..=2 => self.go_history(-1, term),
                        3..=5 => self.go_history(1, term),
                        6..=8 => self.reload(term),
                        _ => self.open_address(),
                    };
                }
                if matches!(self.mode, Mode::Address { .. }) {
                    self.mode = Mode::Browse;
                }
                if row >= TOP && row < self.rows - BOTTOM {
                    // Links: we know exactly which link a cell belongs to, so follow it
                    // directly (Ctrl+click opens it in a new tab).
                    if let Some(href) = self.link_at(col, row) {
                        if m.modifiers.contains(KeyModifiers::CONTROL) {
                            return self.new_tab(&href, term);
                        }
                        if let Ok(u) = Url::parse(&href) {
                            return self.navigate(Engine::get_request(u), true, term);
                        }
                    }
                    if self.click_video(col, row) {
                        return;
                    }
                    let now = self.now();
                    let Some(p) = self.tabs[self.cur].page.as_ref() else { return };
                    let down = self.pointer(p, col, row, MouseEventButton::Main, true);
                    let up = self.pointer(p, col, row, MouseEventButton::Main, false);
                    let p = self.tabs[self.cur].page.as_mut().unwrap();
                    p.doc.handle_ui_event(UiEvent::new(UiEventData::PointerDown(down), now));
                    p.doc.handle_ui_event(UiEvent::new(UiEventData::PointerUp(up), now));
                    // Run the default actions the events queued (link clicks, form submits).
                    p.doc.poll(None);
                    crate::engine::resolve(&mut p.doc);
                }
            }
            MouseEventKind::Down(MouseButton::Middle) if row >= TOP => {
                // Middle-click a link: open it in a new tab.
                if let Some(href) = self.link_at(col, row) {
                    self.new_tab(&href, term);
                }
            }
            MouseEventKind::Moved => {
                let link = self.link_at(col, row);
                let id = link.as_ref().map(|_| self.link_id_at(col, row)).unwrap_or(0);
                if id != self.hover {
                    self.hover = id;
                    self.status = link.unwrap_or_default();
                    self.dirty = true;
                }
                if row >= TOP && row < self.rows - BOTTOM {
                    let now = self.now();
                    if let Some(p) = self.tabs[self.cur].page.as_ref() {
                        let ev = self.pointer(p, col, row, MouseEventButton::Main, false);
                        let p = self.tabs[self.cur].page.as_mut().unwrap();
                        p.doc.handle_ui_event(UiEvent::new(UiEventData::PointerMove(ev), now));
                        if p.doc.has_changes() {
                            crate::engine::resolve(&mut p.doc);
                            self.dirty = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Click a video: start it, or pause and go on. False when it is not one.
    fn click_video(&mut self, col: u16, row: u16) -> bool {
        let Some(cell) = self.last_grid.as_ref().and_then(|g| g.get(col as i32, (row - TOP) as i32)) else { return false };
        if cell.img == VIDEO {
            if let Some(p) = &self.tabs[self.cur].player {
                p.toggle_pause();
            }
            return true;
        }
        if cell.video != 0 {
            self.play(Place::Node(blitz_dom::NodeId::from_u64(cell.video)));
            return true;
        }
        false
    }

    fn link_id_at(&self, col: u16, row: u16) -> u64 {
        if row < TOP {
            return 0;
        }
        let Some(grid) = self.last_grid.as_ref() else { return 0 };
        grid.get(col as i32, (row - TOP) as i32).map(|c| c.link).unwrap_or(0)
    }

    fn link_at(&self, col: u16, row: u16) -> Option<String> {
        let id = self.link_id_at(col, row);
        if id == 0 {
            return None;
        }
        let p = self.tabs[self.cur].page.as_ref()?;
        let href = p.doc.get_node(blitz_dom::NodeId::from_u64(id))?.attr(blitz_dom::local_name!("href"))?;
        p.url.join(href).ok().map(|u| u.to_string())
    }

    fn click_tab_bar(&mut self, col: u16, term: &mut Term) {
        let mut x = 0u16;
        for (i, t) in self.tabs.iter().enumerate() {
            let w = tab_label(&t.title()).chars().count() as u16 + 3;
            if col < x + w {
                if col >= x + w - 3 {
                    return self.close_tab(i);
                }
                self.cur = i;
                return;
            }
            x += w;
        }
        if col < x + 3 {
            self.new_tab(HOME, term);
            self.open_address();
        }
    }

    fn draw(&mut self, term: &mut Term) -> std::io::Result<()> {
        let page_rows = self.page_rows();
        let mut grid = self.video_grid(self.tabs[self.cur].player.as_ref().map(|p| p.place));
        let view = grid.as_ref().and_then(|g| View::of(g, TOP, self.gfx.protocol(), self.gfx.cell()));
        let cur = self.cur;
        for (i, t) in self.tabs.iter_mut().enumerate() {
            if let Some(p) = t.player.as_mut() {
                let view = if i == cur { view.clone() } else { None };
                if view.is_none() && p.is_shown() {
                    self.gfx.forget(p.kitty_ids);
                }
                p.set_view(view);
            }
        }
        let hover = self.hover;
        // Scaling images takes a moment, so do it before anything reaches the screen.
        // Then cells and images appear together, where the terminal can do that.
        let pictures = self.gfx.frame(grid.as_ref(), TOP);
        if self.gfx.is_on() {
            queue!(term.backend_mut(), BeginSynchronizedUpdate)?;
        }
        term.draw(|f| {
            let area = f.area();
            let buf = f.buffer_mut();
            self.draw_tabs(buf, area);
            self.draw_address(buf, area);
            let page_area = Rect { x: 0, y: TOP, width: area.width, height: page_rows.min(area.height.saturating_sub(TOP)) };
            match &grid {
                Some(g) => blit(g, buf, page_area, hover),
                None => {
                    let msg = self.tabs[self.cur].error.clone().unwrap_or_default();
                    buf.set_string(2, TOP + 1, format!("Could not open this page: {msg}"), Style::default().fg(Color::Red));
                }
            }
            self.draw_status(buf, area);
            if let Mode::Address { buf: b, cursor } = &self.mode {
                let x = 10 + b[..*cursor].chars().count() as u16;
                f.set_cursor_position((x.min(area.width.saturating_sub(1)), 1));
            }
        })?;
        if self.gfx.is_on() {
            let out = term.backend_mut();
            out.write_all(pictures.as_bytes())?;
            execute!(out, EndSynchronizedUpdate)?;
        }
        if let Some(g) = &mut grid {
            // Only the cells are needed from here on; let the image data go.
            g.images = Vec::new();
        }
        self.last_grid = grid;
        Ok(())
    }

    fn draw_tabs(&self, buf: &mut Buffer, area: Rect) {
        let bar = Style::default().bg(Color::Rgb(255, 214, 231)).fg(Color::Rgb(90, 30, 60));
        let active = Style::default().bg(Color::Rgb(255, 255, 255)).fg(Color::Rgb(40, 10, 30)).add_modifier(Modifier::BOLD);
        buf.set_style(Rect { x: 0, y: 0, width: area.width, height: 1 }, bar);
        let mut x = 0u16;
        for (i, t) in self.tabs.iter().enumerate() {
            let label = tab_label(&t.title());
            let st = if i == self.cur { active } else { bar };
            buf.set_string(x, 0, &label, st);
            buf.set_string(x + label.chars().count() as u16, 0, " × ", st.remove_modifier(Modifier::BOLD));
            x += label.chars().count() as u16 + 3;
            if x >= area.width {
                break;
            }
        }
        buf.set_string(x, 0, " + ", bar.add_modifier(Modifier::BOLD));
        let brand = " CandyFloss ";
        if area.width as usize > x as usize + 3 + brand.len() {
            buf.set_string(area.width - brand.len() as u16, 0, brand, bar.add_modifier(Modifier::BOLD));
        }
    }

    fn draw_address(&self, buf: &mut Buffer, area: Rect) {
        let base = Style::default().bg(Color::Rgb(250, 240, 245)).fg(Color::Rgb(60, 60, 70));
        buf.set_style(Rect { x: 0, y: 1, width: area.width, height: 1 }, base);
        let tab = &self.tabs[self.cur];
        let dim = base.fg(Color::Rgb(180, 170, 175));
        buf.set_string(0, 1, " ◀ ", if tab.pos > 0 { base } else { dim });
        buf.set_string(3, 1, " ▶ ", if tab.pos + 1 < tab.history.len() { base } else { dim });
        buf.set_string(6, 1, " ⟳ ", base);
        let field = Style::default().bg(Color::Rgb(255, 255, 255)).fg(Color::Rgb(30, 30, 40));
        buf.set_style(Rect { x: 9, y: 1, width: area.width.saturating_sub(10), height: 1 }, field);
        let text = match &self.mode {
            Mode::Address { buf: b, .. } => b.clone(),
            Mode::Browse => {
                let u = tab.url();
                if u == HOME { String::new() } else { u }
            }
        };
        if text.is_empty() && matches!(self.mode, Mode::Browse) {
            buf.set_string(10, 1, "Search or type a web address (Ctrl+L)", field.fg(Color::Rgb(150, 150, 160)));
        } else {
            let lock = if text.starts_with("https://") { "🔒" } else { "" };
            let _ = lock;
            buf.set_stringn(10, 1, &text, area.width.saturating_sub(11) as usize, field);
        }
    }

    fn draw_status(&self, buf: &mut Buffer, area: Rect) {
        let y = area.height.saturating_sub(1);
        let st = Style::default().bg(Color::Rgb(255, 214, 231)).fg(Color::Rgb(90, 30, 60));
        buf.set_style(Rect { x: 0, y, width: area.width, height: 1 }, st);
        let msg = if !self.status.is_empty() {
            self.status.clone()
        } else if !self.video_line.is_empty() && matches!(self.mode, Mode::Browse) {
            self.video_line.clone()
        } else if let Mode::Address { .. } = self.mode {
            "Enter: go   Esc: cancel   Ctrl+U: clear".to_string()
        } else {
            "Ctrl+L address  Alt+←/→ back/fwd  Ctrl+T/W tabs  Space/b page  click links  Tab focus  Ctrl+Q quit".to_string()
        };
        buf.set_stringn(1, y, msg, area.width.saturating_sub(2) as usize, st);
        if let Some(p) = &self.tabs[self.cur].page {
            let total = p.height_rows().max(1);
            let top = (p.doc.viewport_scroll().y / CELL_H as f64) as i32;
            let pct = if total <= self.page_rows() as i32 { 100 } else { ((top + self.page_rows() as i32) * 100 / total).min(100) };
            let s = format!(" {pct:>3}% ");
            if area.width as usize > s.len() + 2 {
                buf.set_string(area.width - s.len() as u16, y, s, st);
            }
        }
    }
}

fn tab_label(title: &str) -> String {
    let t: String = title.chars().take(22).collect();
    format!(" {t}")
}

fn rgb(c: Rgb) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

/// Copy a painted grid into the ratatui buffer.
fn blit(g: &Grid, buf: &mut Buffer, area: Rect, hover: u64) {
    for y in 0..area.height.min(g.h) {
        for x in 0..area.width.min(g.w) {
            let c = &g.cells[y as usize * g.w as usize + x as usize];
            let mut st = Style::default().fg(rgb(c.fg)).bg(rgb(c.bg));
            if c.bold {
                st = st.add_modifier(Modifier::BOLD);
            }
            if c.underline || (c.link != 0 && c.link == hover) {
                st = st.add_modifier(Modifier::UNDERLINED);
            }
            if c.link != 0 && c.link == hover {
                st = st.add_modifier(Modifier::REVERSED);
            }
            if let Some(cell) = buf.cell_mut((area.x + x, area.y + y)) {
                cell.set_char(c.ch).set_style(st);
            }
        }
    }
}

/// The grid as 24-bit ANSI text (used by --dump).
pub fn grid_to_ansi(g: &Grid) -> String {
    let mut out = String::new();
    for y in 0..g.h as usize {
        let mut last: Option<(Rgb, Rgb, bool, bool)> = None;
        for x in 0..g.w as usize {
            let c = &g.cells[y * g.w as usize + x];
            let key = (c.fg, c.bg, c.bold, c.underline);
            if last != Some(key) {
                out.push_str(&format!(
                    "\x1b[0;{}{}38;2;{};{};{};48;2;{};{};{}m",
                    if c.bold { "1;" } else { "" },
                    if c.underline { "4;" } else { "" },
                    c.fg.0, c.fg.1, c.fg.2, c.bg.0, c.bg.1, c.bg.2
                ));
                last = Some(key);
            }
            out.push(c.ch);
        }
        out.push_str("\x1b[0m\n");
    }
    out
}

