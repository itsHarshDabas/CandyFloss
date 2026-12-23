# CandyFloss

A memory-light web browser for the terminal, on Windows and Linux. It is the
terminal sibling of CottonCandy.

CandyFloss shows real page layout, not a column of plain text. Columns,
flexbox, grid, tables, colours, borders and images all come through. It does
this with the [Blitz](https://github.com/DioxusLabs/blitz) engine: html5ever
parses the page, Stylo (Firefox's CSS engine) styles it, and Taffy and Parley
lay it out. CandyFloss then paints the result into terminal cells. It runs no
JavaScript, which is where most of a normal browser's memory goes.

This is **v0.1**, the first release. See [CHANGELOG.md](CHANGELOG.md).

## What works

- Real layout drawn as text, so text stays sharp and selectable in your terminal.
- Images in full resolution where the terminal can show them (see below), and as
  half-block pixels (`▀` with two colours per cell) everywhere else.
- Videos with sound, inside the page: `<video>` elements, YouTube links and
  embeds, and other sites yt-dlp knows (see [Videos](#videos)).
- Tabs, address bar (a web address or a search through Bing), back, forward and reload.
- Mouse: click links, buttons and form fields, scroll with the wheel. Hovering
  a link highlights it and shows where it goes.
- Forms: text and password fields, checkboxes, radio buttons, submit by GET
  and POST, and cookies for the session.
- Middle-click or Ctrl+click opens a link in a new tab.

## Keys

| Key | Action |
| --- | --- |
| Ctrl+L, F6, `o` | Address bar |
| Alt+Left / Alt+Right, `H` / `L`, Backspace | Back / forward |
| F5, Ctrl+R | Reload |
| Ctrl+T, `t` | New tab |
| Ctrl+W, `x` | Close tab |
| Ctrl+PgDn / Ctrl+PgUp, Alt+1..9 | Switch tab |
| `j` / `k`, arrows, wheel | Scroll |
| Space / `b`, PgDn / PgUp | Page down / up |
| Home / End, `G` | Top / bottom |
| `v` | Play the video on this page |
| Tab | Focus the next link or field |
| Esc | Leave a text field |
| Ctrl+Q, `q` | Quit |

## Download

Get the latest build from [Releases](https://github.com/itsHarshDabas/CandyFloss/releases/latest):
the `.tar.gz` for Linux (x86_64) or the `.zip` for Windows (x86_64). Unpack it
and run `candyfloss` (or `candyfloss.exe`) with a web address.

## Build and run

```sh
git clone https://github.com/itsHarshDabas/CandyFloss && cd CandyFloss
cargo build --release
./target/release/candyfloss https://en.wikipedia.org/wiki/Cotton_candy
```

On Windows, run `target\release\candyfloss.exe` in Windows Terminal. A
terminal with 24-bit colour looks best. Windows Terminal, WezTerm, kitty,
GNOME Terminal and Konsole all have it.

`candyfloss --dump [--cols N] [--rows N] URL` prints a page as ANSI text and
exits. It is handy for tests and for checking how a page lays out.

## Images

CandyFloss asks the terminal at startup what it supports and picks the best way
to draw images:

- **Kitty graphics**: full colour. kitty is tested; other terminals that
  answer the same question should work too.
- **Sixel**: real pixels in up to 256 colours per image, with dithering.
  Windows Terminal has Sixel from version 1.22, and xterm has it when started
  as a VT340 (`xterm -ti vt340`).
- **Blocks**: any other terminal.

`--images kitty|sixel|blocks` overrides the choice.

## Videos

Click a video, or press `v`, to play it where it sits on the page. The page
around it stays usable. YouTube links open a small page with the video, its title
and its channel. On a page that only builds its player with JavaScript, `v` asks
yt-dlp for the video and plays it over the whole page.

| Key | While a video plays |
| --- | --- |
| Space, click | Pause / go on |
| Left / Right | Back / forward 5 seconds |
| `9` / `0`, `m` | Volume down / up, mute |
| `f` | Whole page / back into its box |
| `s`, Esc | Stop |

This needs [mpv](https://mpv.io), and [yt-dlp](https://github.com/yt-dlp/yt-dlp)
for YouTube and similar sites. Neither runs until you play something.

- Windows: `winget install shinchiro.mpv yt-dlp.yt-dlp`, then open a new terminal.
- Arch: `sudo pacman -S mpv yt-dlp deno`. Debian and Ubuntu: `sudo apt install mpv`,
  and yt-dlp from its own site, because the packaged one is too old for YouTube.

yt-dlp needs a JavaScript runtime such as Deno for YouTube; winget installs it along.
YouTube sometimes asks for a sign-in to prove you are not a bot. CandyFloss
then shows yt-dlp's message and does not play the video.

Videos use the same output as images: Kitty graphics, Sixel or blocks. Frames the
terminal has no time for are dropped, so the picture stays in step with the sound,
and the status line shows how many it gets per second. If that is low, make the
window smaller or use `--images blocks`. mpv 0.40 or newer gives a sharper picture,
because older versions are too slow at more than 640 × 360.

## How the layout maps onto the terminal

Every page is laid out with one monospace font, DejaVu Sans Mono (bundled), at
the size where a glyph is exactly 8 px wide, with a 16 px line height. So
one terminal cell is 8 × 16 CSS px. A page 960 px wide fills 120 columns, and
boxes, columns and table cells land on the right cells. Headings keep their
colour and weight but not their size, because a terminal has one text size.

## Memory

Measured with `bench/bench.py`, the same 15 real sites for every browser, PSS
of all the browser's processes 25 s after launch (median of 2 runs, Linux,
no sandbox). CottonCandy is v1.2.4 and Chrome is 158. See [CottonCandy PR 29](https://github.com/itsHarshDabas/CottonCandy-Browser/pull/29) for
the table.

## Known gaps

- No JavaScript, so pages built entirely by scripts show little. The plan's
  full-engine switch (CEF) is the fallback for those.
- SVG images are not drawn yet.
- Inline margins between links are not kept, so a few words run together
  ("Hacker Newsnew").
- Background tabs keep their full layout. Dropping it is planned and would cut
  the 15-tab number a lot.

The bundled font is DejaVu Sans Mono; see `assets/fonts/LICENSE-DejaVu.txt`.
