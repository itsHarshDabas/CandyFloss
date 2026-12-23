//! CandyFloss: a memory-light terminal web browser.
//!
//! The lite engine (Blitz layout painted as terminal cells) inside a
//! ratatui/crossterm shell with tabs, an address bar, mouse and keyboard.

mod app;
mod engine;
mod gfx;
mod paint;
mod video;

use std::io::Write;

fn usage() -> ! {
    eprintln!(
        "CandyFloss {}\n\nUsage:\n  candyfloss [URL ...]                 browse (each URL opens in a tab)\n  candyfloss --images auto|kitty|sixel|blocks [URL ...]\n                                       choose how images are drawn (default: auto)\n  candyfloss --dump [--cols N] [--rows N] URL\n                                       print the laid-out page as ANSI text and exit",
        env!("CARGO_PKG_VERSION")
    );
    std::process::exit(2)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut urls = Vec::new();
    let mut dump = false;
    let mut images = None;
    let (mut cols, mut rows) = (120u16, 0u16);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--dump" => dump = true,
            "--cols" => cols = args.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| usage()),
            "--rows" => rows = args.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| usage()),
            "--images" => {
                images = match args.next().as_deref() {
                    Some("auto") => None,
                    Some("kitty") => Some(gfx::Protocol::Kitty),
                    Some("sixel") => Some(gfx::Protocol::Sixel),
                    Some("blocks") => Some(gfx::Protocol::Blocks),
                    _ => usage(),
                }
            }
            "-h" | "--help" => usage(),
            "-V" | "--version" => {
                println!("candyfloss {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            _ => urls.push(a),
        }
    }

    // One small runtime for networking; layout and painting stay on the main thread.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let _guard = rt.enter();

    if dump {
        let Some(url) = urls.first() else { usage() };
        let engine = engine::Engine::new();
        let url = app::parse_input(url);
        let fetched = if url.as_str() == app::HOME {
            Ok((url, app::HOME_HTML.to_string()))
        } else {
            match engine.video_page(&rt, &url) {
                Some(page) => Ok(page),
                None => engine.fetch(&rt, engine::Engine::get_request(url)),
            }
        };
        let (final_url, html) = match fetched {
            Ok(v) => v,
            Err(e) => {
                eprintln!("candyfloss: {e}");
                std::process::exit(1)
            }
        };
        let mut page = engine.build(&html, final_url, cols, rows.max(40));
        // Let images arrive for a moment.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < until {
            page.poll();
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let height = if rows == 0 { page.height_rows().clamp(1, 2000) as u16 } else { rows };
        page.resize(cols, height);
        let grid = paint::paint(&page.doc, cols, height, page.painted_videos(None, ""));
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(app::grid_to_ansi(&grid).as_bytes());
        return;
    }

    if let Err(e) = app::run(&rt, urls, images) {
        eprintln!("candyfloss: {e}");
        std::process::exit(1);
    }
}
