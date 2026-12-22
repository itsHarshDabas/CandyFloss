# Changelog

## Unreleased

- Videos play inside the page, with sound: `<video>` elements, YouTube links and
  embeds, and other sites yt-dlp knows. Click one or press `v`. Needs mpv, and
  yt-dlp for YouTube and similar sites.
- Images are drawn with real pixels in terminals that support Kitty graphics or
  Sixel. Other terminals keep the half-block pixels. `--images` overrides the
  choice.
- See-through boxes over an image now tint all of it, not every other half row.

## v0.1

The first release of CandyFloss, a memory-light web browser for the terminal on
Windows and Linux. It lays pages out with the Blitz engine (html5ever, Stylo,
Taffy, Parley) and paints them into terminal cells, so columns, flexbox, grid,
tables, colours and images come through. It runs no JavaScript.

- Real page layout drawn as text, and images as half-block pixels.
- Tabs, an address bar (a web address or a Bing search), back, forward and reload.
- Mouse: click links, buttons and fields, wheel scrolling, link hover with the
  target shown.
- Forms: text and password fields, checkboxes, radio buttons, GET and POST, and
  session cookies.
- `candyfloss --dump URL` prints a page as ANSI text.
- Memory (PSS, 15 real sites): about 25 MB with 1 tab, 29 MB with 5 and 113 MB
  with 15, against 520 / 592 / 894 MB for Chrome.

Downloads: `candyfloss-v0.1-x86_64-unknown-linux-gnu.tar.gz` for Linux and
`candyfloss-v0.1-x86_64-pc-windows-msvc.zip` for Windows. Check them against
`SHA256SUMS`.

Known gaps: no JavaScript, no SVG images yet, some inline spacing between links
is lost, and background tabs keep their full layout.
