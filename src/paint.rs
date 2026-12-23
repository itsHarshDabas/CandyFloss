//! Paints a laid-out Blitz document into a grid of terminal cells: real text in
//! its real place and colour, box backgrounds, borders, form controls, and
//! images as half-block pixels (two vertical pixels per cell). It also notes
//! which cells belong to which image, so `gfx` can put real pixels there.

use std::collections::HashMap;

use blitz_dom::node::{ListItemLayoutPosition, Marker, NodeData, RasterImageData};
use blitz_dom::{BaseDocument, CopyStyleGetters, Node, NodeId, local_name};
use parley::PositionedLayoutItem;
use parley::fontique::Blob;
use style::properties::ComputedValues;
use style::values::computed::Overflow;
use style::values::specified::box_::DisplayOutside;

use crate::engine::{CELL_H, CELL_W, is_video};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub const WHITE: Rgb = Rgb(255, 255, 255);
    pub const BLACK: Rgb = Rgb(0, 0, 0);
    fn mix(self, o: Rgb, a: f32) -> Rgb {
        let m = |x: u8, y: u8| (x as f32 * (1.0 - a) + y as f32 * a).round() as u8;
        Rgb(m(self.0, o.0), m(self.1, o.1), m(self.2, o.2))
    }
}

/// `Cell::img` for cells that show the playing video.
pub const VIDEO: u32 = u32::MAX;

#[derive(Clone, Copy, Debug)]
pub struct Cell {
    pub ch: char,
    pub fg: Rgb,
    pub bg: Rgb,
    pub bold: bool,
    pub underline: bool,
    /// Node id of the `<a href>` this cell belongs to (0 = none).
    pub link: u64,
    /// Node id of the video box this cell belongs to (0 = none).
    pub video: u64,
    /// The image this cell shows, as 1 + its index in `Grid::images` (0 = none).
    pub img: u32,
    /// The colour behind that image.
    pub under: Rgb,
    /// A see-through box painted over that image: its colour and opacity.
    pub tint: (Rgb, f32),
}

impl Cell {
    fn blank(bg: Rgb) -> Cell {
        Cell {
            ch: ' ',
            fg: Rgb::BLACK,
            bg,
            bold: false,
            underline: false,
            link: 0,
            video: 0,
            img: 0,
            under: bg,
            tint: (Rgb::BLACK, 0.0),
        }
    }
    /// Lay a see-through colour over the image in this cell.
    fn add_tint(&mut self, c: Rgb, a: f32) {
        let (old, old_a) = self.tint;
        let total = a + old_a * (1.0 - a);
        self.tint = (old.mix(c, a / total), total);
    }
}

/// An image on the page and the cells it fills, some of which may be off screen.
pub struct ImageRef {
    /// RGBA pixels, shared with the document.
    pub data: Blob<u8>,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub cols: u32,
    pub rows: u32,
}

/// The box of the playing video, in cells; part of it may be off screen.
#[derive(Clone, Copy)]
pub struct VideoBox {
    pub x: i32,
    pub y: i32,
    pub cols: u16,
    pub rows: u16,
}

pub struct Grid {
    pub w: u16,
    pub h: u16,
    pub cells: Vec<Cell>,
    pub images: Vec<ImageRef>,
    pub video: Option<VideoBox>,
}

impl Grid {
    pub fn new(w: u16, h: u16, bg: Rgb) -> Self {
        Grid { w, h, cells: vec![Cell::blank(bg); w as usize * h as usize], images: Vec::new(), video: None }
    }
    /// A grid that is all video. `loading` is shown until the first frame.
    pub fn all_video(w: u16, h: u16, loading: &str) -> Self {
        let mut g = Grid::new(w, h, Rgb::BLACK);
        g.set_video(Clip { x0: 0, y0: 0, x1: w as i32, y1: h as i32 }, Clip { x0: 0, y0: 0, x1: w as i32, y1: h as i32 }, 0, loading);
        g
    }
    fn set_video(&mut self, bx: Clip, clip: Clip, node: u64, loading: &str) {
        let r = bx.intersect(clip);
        for y in r.y0..r.y1 {
            for x in r.x0..r.x1 {
                if let Some(c) = self.at(x, y) {
                    // A colour nothing else uses, so that these cells are always
                    // written again (which clears the video) once it stops.
                    *c = Cell { fg: Rgb(1, 2, 3), video: node, img: VIDEO, ..Cell::blank(Rgb::BLACK) };
                }
            }
        }
        self.caption(bx, clip, loading, Rgb(200, 200, 205));
        self.video = Some(VideoBox { x: bx.x0, y: bx.y0, cols: (bx.x1 - bx.x0) as u16, rows: (bx.y1 - bx.y0) as u16 });
    }
    /// Centred text on the middle row of a box.
    fn caption(&mut self, bx: Clip, clip: Clip, text: &str, fg: Rgb) {
        let n = text.chars().count() as i32;
        let (x, y) = (bx.x0 + (bx.x1 - bx.x0 - n) / 2, bx.y0 + (bx.y1 - bx.y0) / 2);
        for (i, ch) in text.chars().enumerate() {
            let x = x + i as i32;
            if bx.contains(x, y) && clip.contains(x, y) {
                if let Some(c) = self.at(x, y) {
                    (c.ch, c.fg, c.bg, c.bold) = (ch, fg, Rgb::BLACK, true);
                }
            }
        }
    }
    pub fn get(&self, x: i32, y: i32) -> Option<&Cell> {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return None;
        }
        self.cells.get(y as usize * self.w as usize + x as usize)
    }
    fn at(&mut self, x: i32, y: i32) -> Option<&mut Cell> {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return None;
        }
        self.cells.get_mut(y as usize * self.w as usize + x as usize)
    }
}

/// A clip rectangle in cell coordinates (x0,y0 inclusive; x1,y1 exclusive).
#[derive(Clone, Copy)]
struct Clip {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}
impl Clip {
    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
    fn intersect(&self, o: Clip) -> Clip {
        Clip { x0: self.x0.max(o.x0), y0: self.y0.max(o.y0), x1: self.x1.min(o.x1), y1: self.y1.min(o.y1) }
    }
    fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }
}

// Snap px to cells. Boxes often sit on half cells (a 20px margin is 2.5 cells);
// flooring with a small bias keeps neighbouring glyphs in neighbouring cells.
fn cx(px: f32) -> i32 {
    ((px + 1.0) / CELL_W).floor() as i32
}
fn cy(px: f32) -> i32 {
    ((px + 2.0) / CELL_H).floor() as i32
}

fn color_of(c: &style::color::AbsoluteColor) -> (Rgb, f32) {
    let s = c.to_color_space(style::color::ColorSpace::Srgb);
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    (Rgb(ch(s.components.0), ch(s.components.1), ch(s.components.2)), s.alpha)
}

fn text_color(styles: &ComputedValues) -> (Rgb, f32) {
    color_of(&styles.clone_color())
}

fn bg_color(styles: &ComputedValues) -> (Rgb, f32) {
    let cur = styles.clone_color();
    color_of(&styles.get_background().background_color.resolve_to_absolute(&cur))
}

pub struct Painter<'a> {
    doc: &'a BaseDocument,
    grid: Grid,
    /// Viewport scroll in px (vertical only).
    scroll_y: f32,
    focused: Option<NodeId>,
    videos: Videos<'a>,
}

/// The page's videos: their preview pictures, and which one plays.
#[derive(Clone, Copy)]
pub struct Videos<'a> {
    pub posters: &'a HashMap<NodeId, RasterImageData>,
    pub playing: Option<NodeId>,
    /// Shown in the playing box until its first frame.
    pub loading: &'a str,
}

/// Paint the visible part of `doc` into a `cols` x `rows` grid.
pub fn paint(doc: &BaseDocument, cols: u16, rows: u16, videos: Videos) -> Grid {
    let canvas = canvas_bg(doc);
    let scroll_y = doc.viewport_scroll().y as f32;
    let mut p = Painter { doc, grid: Grid::new(cols, rows, canvas), scroll_y, focused: doc.get_focussed_node_id(), videos };
    if let Some(root) = doc.try_root_element() {
        let clip = Clip { x0: 0, y0: 0, x1: cols as i32, y1: rows as i32 };
        p.element(root.id, 0.0, -scroll_y, clip);
    }
    p.grid
}

fn canvas_bg(doc: &BaseDocument) -> Rgb {
    let Some(root) = doc.try_root_element() else { return Rgb::WHITE };
    let mut candidates = vec![root.id];
    candidates.extend(
        root.children
            .iter()
            .copied()
            .filter(|id| doc.get_node(*id).is_some_and(|n| n.data.is_element_with_tag_name(&local_name!("body")))),
    );
    for id in candidates {
        if let Some(s) = doc.get_node(id).and_then(|n| n.primary_styles()) {
            let (c, a) = bg_color(&s);
            if a > 0.0 {
                return Rgb::WHITE.mix(c, a);
            }
        }
    }
    Rgb::WHITE
}

impl<'a> Painter<'a> {
    fn node(&self, id: NodeId) -> &'a Node {
        &self.doc.tree()[id]
    }

    fn element(&mut self, id: NodeId, px: f32, py: f32, clip: Clip) {
        let node = self.node(id);
        if !matches!(node.data, NodeData::Element(_) | NodeData::AnonymousBlock(_)) {
            return;
        }
        let Some(styles) = node.primary_styles() else { return };
        if styles.clone_display().outside() == DisplayOutside::None {
            return;
        }
        if node.data.is_element_with_tag_name(&local_name!("input")) && node.attr(local_name!("type")) == Some("hidden") {
            return;
        }
        let visible = styles.get_inherited_box().visibility
            == style::computed_values::visibility::T::Visible;
        if styles.get_effects().opacity < 0.05 {
            return;
        }

        let layout = *node.final_layout();
        let x = px + layout.location.x;
        let y = py + layout.location.y;
        let (w, h) = (layout.size.width, layout.size.height);

        let bx = Clip { x0: cx(x), y0: cy(y), x1: cx(x + w), y1: cy(y + h) };

        // Cull boxes (and their overflow) that are entirely outside the clip.
        let ov = node.scrollable_overflow();
        let reach = Clip {
            x0: cx(x + ov.x0 as f32).min(bx.x0),
            y0: cy(y + ov.y0 as f32).min(bx.y0),
            x1: cx(x + ov.x1 as f32).max(bx.x1),
            y1: cy(y + ov.y1 as f32).max(bx.y1),
        };
        if reach.intersect(clip).is_empty() && !(reach.x0 == reach.x1 || reach.y0 == reach.y1) {
            return;
        }

        if visible {
            self.background(&styles, bx, clip);
            self.borders(&styles, &layout, x, y, clip);
        }

        // Clip children when overflow is not visible.
        let mut child_clip = clip;
        let ob = styles.get_box();
        let pad_box = Clip {
            x0: cx(x + layout.border.left),
            y0: cy(y + layout.border.top),
            x1: cx(x + w - layout.border.right),
            y1: cy(y + h - layout.border.bottom),
        };
        if ob.overflow_x != Overflow::Visible {
            child_clip.x0 = child_clip.x0.max(pad_box.x0);
            child_clip.x1 = child_clip.x1.min(pad_box.x1);
        }
        if ob.overflow_y != Overflow::Visible {
            child_clip.y0 = child_clip.y0.max(pad_box.y0);
            child_clip.y1 = child_clip.y1.min(pad_box.y1);
        }
        // Visually-hidden helpers (1px boxes with clip) disappear here.
        if w <= 2.0 || h <= 2.0 {
            if ob.overflow_x != Overflow::Visible || ob.overflow_y != Overflow::Visible {
                return;
            }
        }

        let content_x = x + layout.padding.left + layout.border.left - node.scroll_offset().x as f32;
        let content_y = y + layout.padding.top + layout.border.top - node.scroll_offset().y as f32;

        if visible {
            if let Some(el) = node.element_data() {
                if let Some(img) = el.raster_image_data() {
                    self.image(img, bx, child_clip);
                }
                if is_video(node) {
                    self.video(id, bx, child_clip);
                }
                self.form_control(node, &styles, bx, child_clip);
                if node.flags.is_inline_root() {
                    if let Some(tl) = el.inline_layout_data.as_ref() {
                        let ox = content_x + tl.content_box_subpixel_offset.x;
                        let oy = content_y + tl.content_box_subpixel_offset.y + tl.block_offset;
                        self.text(&tl.layout, &tl.text, ox, oy, child_clip);
                    }
                }
                if let Some(li) = el.list_item_data.as_deref() {
                    if matches!(li.position, ListItemLayoutPosition::Outside(_)) {
                        let m = match &li.marker {
                            Marker::Char(c) => c.to_string(),
                            Marker::String(s) => s.trim_end().to_string(),
                        };
                        let (fg, _) = text_color(&styles);
                        let row = cy(content_y);
                        let col = cx(content_x) - m.chars().count() as i32 - 1;
                        for (i, ch) in m.chars().enumerate() {
                            let ch = if ch == '•' || ch == '◦' || ch == '▪' { ch } else { ch };
                            self.put(col + i as i32, row, ch, fg, false, false, 0, child_clip);
                        }
                    }
                }
            }
        }

        self.children(node, x - node.scroll_offset().x as f32, y - node.scroll_offset().y as f32, child_clip);
    }

    fn children(&mut self, node: &'a Node, x: f32, y: f32, clip: Clip) {
        let tree = self.doc.tree();
        if let Some(sc) = &node.stacking_context {
            for hc in sc.neg_z_hoisted_children() {
                let p = hc.position(tree, node.id);
                self.element(hc.node_id, x + p.x, y + p.y, clip);
            }
        }
        let kids: Vec<NodeId> = node.paint_children.borrow().as_ref().map(|k| k.to_vec()).unwrap_or_default();
        for child_id in kids {
            let child = self.node(child_id);
            let (ox, oy) = if child.position() == style::computed_values::position::T::Fixed
                && Some(node.id) == self.doc.try_root_element().map(|r| r.id)
            {
                (0.0, self.scroll_y)
            } else if let Some(off) = child.lifted_paint_offset(node.id) {
                (off.x, off.y)
            } else {
                (0.0, 0.0)
            };
            self.element(child_id, x + ox, y + oy, clip);
        }
        if let Some(sc) = &node.stacking_context {
            for hc in sc.pos_z_hoisted_children() {
                let p = hc.position(tree, node.id);
                self.element(hc.node_id, x + p.x, y + p.y, clip);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn put(&mut self, x: i32, y: i32, ch: char, fg: Rgb, bold: bool, underline: bool, link: u64, clip: Clip) {
        if !clip.contains(x, y) {
            return;
        }
        if let Some(c) = self.grid.at(x, y) {
            c.ch = ch;
            c.fg = fg;
            c.bold = bold;
            c.underline = underline;
            c.link = link;
            c.img = 0;
        }
    }

    fn background(&mut self, styles: &ComputedValues, bx: Clip, clip: Clip) {
        let (c, a) = bg_color(styles);
        if a <= 0.02 {
            return;
        }
        let r = bx.intersect(clip);
        for yy in r.y0..r.y1 {
            for xx in r.x0..r.x1 {
                if let Some(cell) = self.grid.at(xx, yy) {
                    cell.bg = cell.bg.mix(c, a);
                    // Text underneath a new opaque background is covered.
                    if a > 0.9 {
                        cell.ch = ' ';
                        cell.link = 0;
                        cell.video = 0;
                        cell.img = 0;
                    } else if cell.img != 0 {
                        cell.fg = cell.fg.mix(c, a);
                        cell.add_tint(c, a);
                    }
                }
            }
        }
    }

    fn borders(&mut self, styles: &ComputedValues, l: &taffy::Layout, x: f32, y: f32, clip: Clip) {
        let b = styles.get_border();
        let cur = styles.clone_color();
        let side = |w: f32, col: &style::values::computed::Color| -> Option<Rgb> {
            if w < 0.5 {
                return None;
            }
            let (c, a) = color_of(&col.resolve_to_absolute(&cur));
            (a > 0.2).then_some(c)
        };
        let top = side(l.border.top, &b.border_top_color);
        let bottom = side(l.border.bottom, &b.border_bottom_color);
        let left = side(l.border.left, &b.border_left_color);
        let right = side(l.border.right, &b.border_right_color);
        if top.is_none() && bottom.is_none() && left.is_none() && right.is_none() {
            return;
        }
        let (x0, y0) = (cx(x), cy(y));
        let (x1, y1) = (cx(x + l.size.width) - 1, cy(y + l.size.height) - 1);
        if x1 <= x0 {
            return;
        }
        let tall = y1 > y0;
        let draw = |xx: i32, yy: i32, ch: char, fg: Rgb, this: &mut Self| {
            if clip.contains(xx, yy) {
                if let Some(c) = this.grid.at(xx, yy) {
                    if c.ch == ' ' || "─│┌┐└┘".contains(c.ch) {
                        c.ch = ch;
                        c.fg = fg;
                    }
                }
            }
        };
        if tall {
            if let Some(c) = top {
                for xx in x0..=x1 {
                    draw(xx, y0, '─', c, self);
                }
            }
            if let Some(c) = bottom {
                for xx in x0..=x1 {
                    draw(xx, y1, '─', c, self);
                }
            }
            if let Some(c) = left {
                for yy in y0..=y1 {
                    draw(x0, yy, '│', c, self);
                }
            }
            if let Some(c) = right {
                for yy in y0..=y1 {
                    draw(x1, yy, '│', c, self);
                }
            }
            if top.is_some() && left.is_some() {
                draw(x0, y0, '┌', top.unwrap(), self);
            }
            if top.is_some() && right.is_some() {
                draw(x1, y0, '┐', top.unwrap(), self);
            }
            if bottom.is_some() && left.is_some() {
                draw(x0, y1, '└', bottom.unwrap(), self);
            }
            if bottom.is_some() && right.is_some() {
                draw(x1, y1, '┘', bottom.unwrap(), self);
            }
        } else if let Some(c) = bottom.or(top) {
            // A one-row box: a rule is the most a single row can show.
            if l.size.height < 4.0 {
                for xx in x0..=x1 {
                    draw(xx, y0, '─', c, self);
                }
            }
        }
    }

    fn text(&mut self, layout: &parley::Layout<blitz_dom::node::TextBrush>, text: &str, ox: f32, oy: f32, clip: Clip) {
        // Lines stack one row each. A line made taller by a superscript or a
        // larger inline would otherwise round to a skipped row.
        let mut prev: Option<(i32, f32)> = None;
        for line in layout.lines() {
            let m = line.metrics();
            let row = match prev {
                None => cy(oy + m.block_min_coord),
                Some((r, top)) => r + ((m.block_min_coord - top) / CELL_H).round().max(1.0) as i32,
            };
            prev = Some((row, m.block_min_coord));
            if row < clip.y0 || row >= clip.y1 {
                continue;
            }
            // Glyph runs give positions (they include inline margins and padding);
            // the line's clusters, in the same order, give the characters.
            let base_col = cx(ox);
            let clusters: Vec<_> = line.runs().flat_map(|r| r.visual_clusters().collect::<Vec<_>>()).collect();
            let mut idx = 0usize;
            for item in line.items() {
                match item {
                    PositionedLayoutItem::InlineBox(_) => {
                        while idx < clusters.len() && !is_object(&clusters[idx], text) {
                            idx += 1;
                        }
                        idx += 1;
                    }
                    PositionedLayoutItem::GlyphRun(gr) => {
                        let brush = gr.style().brush.id;
                        let (fg, bold, link, ul) = self.text_style(brush);
                        let underline = ul || gr.style().underline.is_some();
                        let mut acc = 0.0f32;
                        while idx < clusters.len() && acc < gr.advance() - 0.01 {
                            let cl = &clusters[idx];
                            idx += 1;
                            if is_object(cl, text) {
                                continue;
                            }
                            let adv = cl.advance();
                            let ch = text.get(cl.text_range()).and_then(|s| s.chars().next()).unwrap_or(' ');
                            let ch = if ch.is_control() || ch == '\u{a0}' { ' ' } else { ch };
                            if adv > 0.1 {
                                // Count from the run start so float error never stacks two glyphs.
                                let col = base_col + ((gr.offset() + acc) / CELL_W).round() as i32;
                                if ch != ' ' {
                                    self.put(col, row, ch, fg, bold, underline, link, clip);
                                } else if link != 0 || underline {
                                    self.put(col, row, ' ', fg, bold, underline, link, clip);
                                }
                            }
                            acc += adv;
                        }
                    }
                }
            }
        }
    }

    /// Colour, weight, link and underline for text that belongs to `id`.
    fn text_style(&self, id: NodeId) -> (Rgb, bool, u64, bool) {
        let node = self.node(id);
        let styles = node.primary_styles();
        let (mut fg, a) = styles.as_ref().map(|s| text_color(s)).unwrap_or((Rgb::BLACK, 1.0));
        if a < 1.0 {
            fg = Rgb::WHITE.mix(fg, a.max(0.4));
        }
        let bold = styles.as_ref().is_some_and(|s| s.get_font().font_weight.value() >= 600.0);
        let underline = styles.as_ref().is_some_and(|s| {
            !s.get_text().text_decoration_line.is_empty()
                && s.get_text().text_decoration_line.contains(style::values::specified::TextDecorationLine::UNDERLINE)
        });
        let mut link = 0;
        let mut cur = Some(id);
        while let Some(nid) = cur {
            let n = self.node(nid);
            if n.data.is_element_with_tag_name(&local_name!("a")) && n.attr(local_name!("href")).is_some() {
                link = nid.as_u64();
                break;
            }
            cur = n.parent;
        }
        (fg, bold, link, underline)
    }

    fn form_control(&mut self, node: &Node, styles: &ComputedValues, bx: Clip, clip: Clip) {
        let Some(el) = node.element_data() else { return };
        let (fg, _) = text_color(styles);
        let focused = self.focused == Some(node.id);
        if let Some(checked) = el.checkbox_input_checked() {
            let radio = node.attr(local_name!("type")) == Some("radio");
            let s = match (radio, checked) {
                (true, true) => "(•)",
                (true, false) => "( )",
                (false, true) => "[x]",
                (false, false) => "[ ]",
            };
            for (i, ch) in s.chars().enumerate() {
                self.put(bx.x0 + i as i32, bx.y0, ch, fg, focused, false, 0, clip);
            }
            return;
        }
        if let Some(input) = el.text_input_data() {
            let value = input.editor.text().to_string();
            let password = node.attr(local_name!("type")) == Some("password");
            let (shown, color) = if value.is_empty() {
                let ph = node.attr(local_name!("placeholder")).unwrap_or("").to_string();
                (ph, Rgb(128, 128, 128))
            } else if password {
                ("•".repeat(value.chars().count()), fg)
            } else {
                (value.clone(), fg)
            };
            let row = bx.y0 + ((bx.y1 - bx.y0 - 1) / 2).max(0);
            let (x0, x1) = (bx.x0 + 1, (bx.x1 - 1).max(bx.x0 + 2));
            // Input well: a light tint so the field is visible even with no border.
            for xx in bx.x0..bx.x1.max(bx.x0 + 1) {
                if clip.contains(xx, row) {
                    if let Some(c) = self.grid.at(xx, row) {
                        c.bg = c.bg.mix(Rgb(230, 230, 236), if focused { 0.9 } else { 0.5 });
                        c.ch = ' ';
                        c.img = 0;
                    }
                }
            }
            let width = (x1 - x0).max(1) as usize;
            let chars: Vec<char> = shown.chars().collect();
            let start = if focused && !value.is_empty() { chars.len().saturating_sub(width - 1) } else { 0 };
            for (i, ch) in chars.iter().skip(start).take(width).enumerate() {
                self.put(x0 + i as i32, row, *ch, color, false, false, 0, clip);
            }
            if focused {
                let caret = x0 + (chars.len() - start).min(width - 1) as i32;
                if value.is_empty() {
                    self.put(x0, row, '▏', fg, false, false, 0, clip);
                } else {
                    self.put(caret, row, '▏', fg, false, false, 0, clip);
                }
            }
        }
    }

    /// A video: black where it plays, else its preview picture and a play button.
    fn video(&mut self, id: NodeId, bx: Clip, clip: Clip) {
        let (cw, ch) = (bx.x1 - bx.x0, bx.y1 - bx.y0);
        // Tiny ones are sound players and trackers.
        if cw < 8 || ch < 3 {
            return;
        }
        if self.videos.playing == Some(id) {
            return self.grid.set_video(bx, clip, id.as_u64(), self.videos.loading);
        }
        let r = bx.intersect(clip);
        for y in r.y0..r.y1 {
            for x in r.x0..r.x1 {
                if let Some(c) = self.grid.at(x, y) {
                    *c = Cell::blank(Rgb(24, 24, 28));
                }
            }
        }
        if let Some(p) = self.videos.posters.get(&id) {
            // Fit the picture inside the box, as `object-fit: contain` does.
            let (w, h) = (cw as f32 * CELL_W, ch as f32 * CELL_H);
            let k = (w / p.width as f32).min(h / p.height as f32);
            let cols = ((p.width as f32 * k / CELL_W).round() as i32).clamp(1, cw);
            let rows = ((p.height as f32 * k / CELL_H).round() as i32).clamp(1, ch);
            let (x0, y0) = (bx.x0 + (cw - cols) / 2, bx.y0 + (ch - rows) / 2);
            self.image(p, Clip { x0, y0, x1: x0 + cols, y1: y0 + rows }, clip);
        }
        for y in r.y0..r.y1 {
            for x in r.x0..r.x1 {
                if let Some(c) = self.grid.at(x, y) {
                    c.video = id.as_u64();
                }
            }
        }
        let label = "  ▶ Play  ";
        let n = label.chars().count() as i32;
        let (x0, y0) = (bx.x0 + (cw - n) / 2, bx.y0 + ch / 2);
        for (i, c) in label.chars().enumerate() {
            let x = x0 + i as i32;
            if bx.contains(x, y0) {
                self.put(x, y0, c, Rgb::WHITE, true, false, 0, clip);
                if let Some(cell) = self.grid.at(x, y0).filter(|_| clip.contains(x, y0)) {
                    cell.bg = Rgb(214, 51, 132);
                }
            }
        }
    }

    /// Images as half-blocks: the upper half of each cell is the foreground,
    /// the lower half the background, so each cell shows two pixels.
    fn image(&mut self, img: &blitz_dom::node::RasterImageData, bx: Clip, clip: Clip) {
        let (cw, ch) = (bx.x1 - bx.x0, bx.y1 - bx.y0);
        if cw <= 0 || ch <= 0 || img.width == 0 || img.height == 0 {
            return;
        }
        let data: &[u8] = img.data.data();
        let (iw, ih) = (img.width as usize, img.height as usize);
        let sample = |sx0: f32, sy0: f32, sx1: f32, sy1: f32| -> (Rgb, f32) {
            let (x0, x1) = ((sx0 * iw as f32) as usize, ((sx1 * iw as f32) as usize).max((sx0 * iw as f32) as usize + 1).min(iw));
            let (y0, y1) = ((sy0 * ih as f32) as usize, ((sy1 * ih as f32) as usize).max((sy0 * ih as f32) as usize + 1).min(ih));
            let step_x = ((x1 - x0) / 4).max(1);
            let step_y = ((y1 - y0) / 4).max(1);
            let (mut r, mut g, mut b, mut a, mut n) = (0f32, 0f32, 0f32, 0f32, 0f32);
            let mut yy = y0;
            while yy < y1 {
                let mut xx = x0;
                while xx < x1 {
                    let i = (yy * iw + xx) * 4;
                    if i + 3 < data.len() {
                        let al = data[i + 3] as f32 / 255.0;
                        r += data[i] as f32 * al;
                        g += data[i + 1] as f32 * al;
                        b += data[i + 2] as f32 * al;
                        a += al;
                        n += 1.0;
                    }
                    xx += step_x;
                }
                yy += step_y;
            }
            if a <= 0.0 {
                return (Rgb::WHITE, 0.0);
            }
            (Rgb((r / a) as u8, (g / a) as u8, (b / a) as u8), a / n)
        };
        self.grid.images.push(ImageRef {
            data: img.data.clone(),
            width: img.width,
            height: img.height,
            x: bx.x0,
            y: bx.y0,
            cols: cw as u32,
            rows: ch as u32,
        });
        let index = self.grid.images.len() as u32;
        for row in 0..ch {
            for col in 0..cw {
                let (gx, gy) = (bx.x0 + col, bx.y0 + row);
                if !clip.contains(gx, gy) {
                    continue;
                }
                let fx0 = col as f32 / cw as f32;
                let fx1 = (col + 1) as f32 / cw as f32;
                let fy = row as f32 / ch as f32;
                let half = 0.5 / ch as f32;
                let (top, ta) = sample(fx0, fy, fx1, fy + half);
                let (bot, ba) = sample(fx0, fy + half, fx1, fy + 2.0 * half);
                if let Some(c) = self.grid.at(gx, gy) {
                    let under = c.bg;
                    c.ch = '▀';
                    c.fg = under.mix(top, ta);
                    c.bg = under.mix(bot, ba);
                    c.bold = false;
                    c.underline = false;
                    c.img = index;
                    c.under = under;
                    c.tint = (Rgb::BLACK, 0.0);
                }
            }
        }
    }
}

/// An inline box (inline-block, image, input) sits in the text as U+FFFC.
fn is_object(cl: &parley::Cluster<'_, blitz_dom::node::TextBrush>, text: &str) -> bool {
    text.get(cl.text_range()).is_some_and(|s| s.starts_with('\u{fffc}'))
}
