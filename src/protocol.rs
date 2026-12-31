use std::{
    env,
    io::{self, Write},
    num::NonZeroU16,
};

use base64::Engine;
use ratatui::{
    buffer::{Buffer, CellDiffOption},
    style::{Color, Style},
};
use rustc_hash::FxHashSet;

// By default assume the Iterm2 is the best protocol to use for all terminals *unless* an env
// variable is set that suggests the terminal is probably Kitty.
pub fn auto_detect() -> ImageProtocol {
    if detect_kitty_graphics_protocol() {
        if detect_tmux() {
            ImageProtocol::KittyUnicode(Escapes::Tmux)
        } else {
            ImageProtocol::Kitty
        }
    } else {
        ImageProtocol::Iterm2
    }
}

fn detect_kitty_graphics_protocol() -> bool {
    // kitty
    // https://sw.kovidgoyal.net/kitty/glossary/#envvar-KITTY_WINDOW_ID
    env::var("KITTY_WINDOW_ID").is_ok()
    // ghostty
    // https://ghostty.org/docs/help/terminfo
    || env::var("TERM").ok().is_some_and(|t| t == "xterm-ghostty")
    || env::var("GHOSTTY_RESOURCES_DIR").is_ok()
    // rex
    // TERM is xterm-rex only when its terminfo entry is installed
    || env::var("TERM_PROGRAM").is_ok_and(|t| t == "rex")
    || env::var("TERM").is_ok_and(|t| t == "xterm-rex")
}

// The size of a cell in pixels, (width, height), where the terminal tells it (tmux does, from the
// terminal around it).
pub fn cell_pixels() -> Option<(u16, u16)> {
    let size = ratatui::crossterm::terminal::window_size().ok()?;
    (size.columns > 0 && size.rows > 0 && size.width > 0 && size.height > 0)
        .then(|| (size.width / size.columns, size.height / size.rows))
}

pub fn detect_tmux() -> bool {
    env::var("TMUX").is_ok_and(|tmux| !tmux.is_empty())
        || env::var("TERM").is_ok_and(|term| term.starts_with("tmux"))
        || env::var("TERM_PROGRAM").is_ok_and(|term_program| term_program == "tmux")
}

#[derive(Debug, Clone, Copy)]
pub enum ImageProtocol {
    Iterm2,
    Kitty,
    KittyUnicode(Escapes),
}

// Where the escapes of the kitty protocol go: to the terminal, or through tmux, wrapped for it to
// pass them on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Escapes {
    Direct,
    Tmux,
}

impl Escapes {
    // Through tmux while it runs, see `detect_tmux`.
    pub fn detect() -> Self {
        if detect_tmux() {
            Escapes::Tmux
        } else {
            Escapes::Direct
        }
    }
}

#[derive(Debug, Clone)]
pub struct PreparedImageCell {
    symbol: String,
    style: Style,
    diff_option: CellDiffOption,
}

impl PreparedImageCell {
    pub fn symbol(&self) -> &str {
        &self.symbol
    }

    pub fn style(&self) -> Style {
        self.style
    }

    pub fn diff_option(&self) -> CellDiffOption {
        self.diff_option
    }
}

#[derive(Debug, Clone)]
pub struct PreparedImage {
    cells: Vec<PreparedImageCell>,
    upload_data: Option<String>,
}

impl PreparedImage {
    pub fn cells(&self) -> &[PreparedImageCell] {
        &self.cells
    }

    pub fn take_upload_data(&mut self) -> Option<String> {
        self.upload_data.take()
    }
}

impl ImageProtocol {
    pub fn prepare_image(&self, bytes: &[u8], cell_width: usize, image_id: u32) -> PreparedImage {
        let image = match self {
            ImageProtocol::Iterm2 => iterm2_encode(bytes, cell_width, 1),
            ImageProtocol::Kitty => kitty_encode(bytes, cell_width, 1),
            ImageProtocol::KittyUnicode(escapes) => {
                return kitty_unicode_prepare(bytes, cell_width, image_id, *escapes);
            }
        };
        // the cells under the image erased first (ECH, the cursor staying): they are skipped, so
        // the text the terminal had there would show through the image's transparent pixels, like
        // a subject in a row whose graph is wider now
        let symbol = format!("\x1b[{cell_width}X{image}");
        let mut cells = Vec::with_capacity(cell_width);
        cells.push(PreparedImageCell {
            symbol,
            style: Style::default(),
            // The escape sequence occupies one buffer cell. Covered cells are skipped below,
            // so its string width must not make diffing jump past the image or into another row.
            diff_option: CellDiffOption::ForcedWidth(NonZeroU16::MIN),
        });
        for _ in 1..cell_width {
            cells.push(PreparedImageCell {
                symbol: String::new(),
                style: Style::default(),
                diff_option: CellDiffOption::Skip,
            });
        }
        PreparedImage {
            cells,
            upload_data: None,
        }
    }

    pub fn clear_line(&self, y: u16) {
        match self {
            ImageProtocol::Iterm2 => {}
            ImageProtocol::Kitty => kitty_clear_line(y),
            ImageProtocol::KittyUnicode(_) => {}
        }
    }

    pub fn clear(&self) {
        match self {
            ImageProtocol::Iterm2 => {}
            ImageProtocol::Kitty => kitty_clear(),
            ImageProtocol::KittyUnicode(_) => {}
        }
    }

    pub fn delete_images(&self, image_ids: &[u32]) -> Result<(), std::io::Error> {
        let data: String = image_ids
            .iter()
            .filter_map(|&id| self.delete_image(id))
            .collect();
        if data.is_empty() {
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(data.as_bytes())?;
        stdout.flush()
    }

    // What deletes the image of `image_id` from the terminal; None where images aren't kept by id.
    pub fn delete_image(&self, image_id: u32) -> Option<String> {
        match self {
            ImageProtocol::Iterm2 | ImageProtocol::Kitty => None,
            ImageProtocol::KittyUnicode(escapes) => {
                Some(kitty_unicode_delete_image_encode(image_id, *escapes))
            }
        }
    }
}

const KITTY_PLACEHOLDER: char = '\u{10EEEE}';
static ROW_COLUMN_DIACRITICS: &[char] = &[
    '\u{0305}',
    '\u{030D}',
    '\u{030E}',
    '\u{0310}',
    '\u{0312}',
    '\u{033D}',
    '\u{033E}',
    '\u{033F}',
    '\u{0346}',
    '\u{034A}',
    '\u{034B}',
    '\u{034C}',
    '\u{0350}',
    '\u{0351}',
    '\u{0352}',
    '\u{0357}',
    '\u{035B}',
    '\u{0363}',
    '\u{0364}',
    '\u{0365}',
    '\u{0366}',
    '\u{0367}',
    '\u{0368}',
    '\u{0369}',
    '\u{036A}',
    '\u{036B}',
    '\u{036C}',
    '\u{036D}',
    '\u{036E}',
    '\u{036F}',
    '\u{0483}',
    '\u{0484}',
    '\u{0485}',
    '\u{0486}',
    '\u{0487}',
    '\u{0592}',
    '\u{0593}',
    '\u{0594}',
    '\u{0595}',
    '\u{0597}',
    '\u{0598}',
    '\u{0599}',
    '\u{059C}',
    '\u{059D}',
    '\u{059E}',
    '\u{059F}',
    '\u{05A0}',
    '\u{05A1}',
    '\u{05A8}',
    '\u{05A9}',
    '\u{05AB}',
    '\u{05AC}',
    '\u{05AF}',
    '\u{05C4}',
    '\u{0610}',
    '\u{0611}',
    '\u{0612}',
    '\u{0613}',
    '\u{0614}',
    '\u{0615}',
    '\u{0616}',
    '\u{0617}',
    '\u{0657}',
    '\u{0658}',
    '\u{0659}',
    '\u{065A}',
    '\u{065B}',
    '\u{065D}',
    '\u{065E}',
    '\u{06D6}',
    '\u{06D7}',
    '\u{06D8}',
    '\u{06D9}',
    '\u{06DA}',
    '\u{06DB}',
    '\u{06DC}',
    '\u{06DF}',
    '\u{06E0}',
    '\u{06E1}',
    '\u{06E2}',
    '\u{06E4}',
    '\u{06E7}',
    '\u{06E8}',
    '\u{06EB}',
    '\u{06EC}',
    '\u{0730}',
    '\u{0732}',
    '\u{0733}',
    '\u{0735}',
    '\u{0736}',
    '\u{073A}',
    '\u{073D}',
    '\u{073F}',
    '\u{0740}',
    '\u{0741}',
    '\u{0743}',
    '\u{0745}',
    '\u{0747}',
    '\u{0749}',
    '\u{074A}',
    '\u{07EB}',
    '\u{07EC}',
    '\u{07ED}',
    '\u{07EE}',
    '\u{07EF}',
    '\u{07F0}',
    '\u{07F1}',
    '\u{07F3}',
    '\u{0816}',
    '\u{0817}',
    '\u{0818}',
    '\u{0819}',
    '\u{081B}',
    '\u{081C}',
    '\u{081D}',
    '\u{081E}',
    '\u{081F}',
    '\u{0820}',
    '\u{0821}',
    '\u{0822}',
    '\u{0823}',
    '\u{0825}',
    '\u{0826}',
    '\u{0827}',
    '\u{0829}',
    '\u{082A}',
    '\u{082B}',
    '\u{082C}',
    '\u{082D}',
    '\u{0951}',
    '\u{0953}',
    '\u{0954}',
    '\u{0F82}',
    '\u{0F83}',
    '\u{0F86}',
    '\u{0F87}',
    '\u{135D}',
    '\u{135E}',
    '\u{135F}',
    '\u{17DD}',
    '\u{193A}',
    '\u{1A17}',
    '\u{1A75}',
    '\u{1A76}',
    '\u{1A77}',
    '\u{1A78}',
    '\u{1A79}',
    '\u{1A7A}',
    '\u{1A7B}',
    '\u{1A7C}',
    '\u{1B6B}',
    '\u{1B6D}',
    '\u{1B6E}',
    '\u{1B6F}',
    '\u{1B70}',
    '\u{1B71}',
    '\u{1B72}',
    '\u{1B73}',
    '\u{1CD0}',
    '\u{1CD1}',
    '\u{1CD2}',
    '\u{1CDA}',
    '\u{1CDB}',
    '\u{1CE0}',
    '\u{1DC0}',
    '\u{1DC1}',
    '\u{1DC3}',
    '\u{1DC4}',
    '\u{1DC5}',
    '\u{1DC6}',
    '\u{1DC7}',
    '\u{1DC8}',
    '\u{1DC9}',
    '\u{1DCB}',
    '\u{1DCC}',
    '\u{1DD1}',
    '\u{1DD2}',
    '\u{1DD3}',
    '\u{1DD4}',
    '\u{1DD5}',
    '\u{1DD6}',
    '\u{1DD7}',
    '\u{1DD8}',
    '\u{1DD9}',
    '\u{1DDA}',
    '\u{1DDB}',
    '\u{1DDC}',
    '\u{1DDD}',
    '\u{1DDE}',
    '\u{1DDF}',
    '\u{1DE0}',
    '\u{1DE1}',
    '\u{1DE2}',
    '\u{1DE3}',
    '\u{1DE4}',
    '\u{1DE5}',
    '\u{1DE6}',
    '\u{1DFE}',
    '\u{20D0}',
    '\u{20D1}',
    '\u{20D4}',
    '\u{20D5}',
    '\u{20D6}',
    '\u{20D7}',
    '\u{20DB}',
    '\u{20DC}',
    '\u{20E1}',
    '\u{20E7}',
    '\u{20E9}',
    '\u{20F0}',
    '\u{2CEF}',
    '\u{2CF0}',
    '\u{2CF1}',
    '\u{2DE0}',
    '\u{2DE1}',
    '\u{2DE2}',
    '\u{2DE3}',
    '\u{2DE4}',
    '\u{2DE5}',
    '\u{2DE6}',
    '\u{2DE7}',
    '\u{2DE8}',
    '\u{2DE9}',
    '\u{2DEA}',
    '\u{2DEB}',
    '\u{2DEC}',
    '\u{2DED}',
    '\u{2DEE}',
    '\u{2DEF}',
    '\u{2DF0}',
    '\u{2DF1}',
    '\u{2DF2}',
    '\u{2DF3}',
    '\u{2DF4}',
    '\u{2DF5}',
    '\u{2DF6}',
    '\u{2DF7}',
    '\u{2DF8}',
    '\u{2DF9}',
    '\u{2DFA}',
    '\u{2DFB}',
    '\u{2DFC}',
    '\u{2DFD}',
    '\u{2DFE}',
    '\u{2DFF}',
    '\u{A66F}',
    '\u{A67C}',
    '\u{A67D}',
    '\u{A6F0}',
    '\u{A6F1}',
    '\u{A8E0}',
    '\u{A8E1}',
    '\u{A8E2}',
    '\u{A8E3}',
    '\u{A8E4}',
    '\u{A8E5}',
    '\u{A8E6}',
    '\u{A8E7}',
    '\u{A8E8}',
    '\u{A8E9}',
    '\u{A8EA}',
    '\u{A8EB}',
    '\u{A8EC}',
    '\u{A8ED}',
    '\u{A8EE}',
    '\u{A8EF}',
    '\u{A8F0}',
    '\u{A8F1}',
    '\u{AAB0}',
    '\u{AAB2}',
    '\u{AAB3}',
    '\u{AAB7}',
    '\u{AAB8}',
    '\u{AABE}',
    '\u{AABF}',
    '\u{AAC1}',
    '\u{FE20}',
    '\u{FE21}',
    '\u{FE22}',
    '\u{FE23}',
    '\u{FE24}',
    '\u{FE25}',
    '\u{FE26}',
    '\u{10A0F}',
    '\u{10A38}',
    '\u{1D185}',
    '\u{1D186}',
    '\u{1D187}',
    '\u{1D188}',
    '\u{1D189}',
    '\u{1D1AA}',
    '\u{1D1AB}',
    '\u{1D1AC}',
    '\u{1D1AD}',
    '\u{1D242}',
    '\u{1D243}',
    '\u{1D244}',
];

fn to_base64_str(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

// https://iterm2.com/documentation-images.html
fn iterm2_encode(bytes: &[u8], cell_width: usize, cell_height: usize) -> String {
    format!(
        "\x1b]1337;File=size={};width={};height={};preserveAspectRatio=0;inline=1:{}\u{0007}",
        bytes.len(),
        cell_width,
        cell_height,
        to_base64_str(bytes)
    )
}

// https://sw.kovidgoyal.net/kitty/graphics-protocol/
fn kitty_encode(bytes: &[u8], cell_width: usize, cell_height: usize) -> String {
    // the whole width of the image, to crop it when something covers its end
    let control = kitty_display_control(cell_width as u16, cell_height as u16, png_width(bytes));
    format!(
        "\x1b_Ga=d,d=C;\x1b\\{}",
        kitty_chunks(bytes, &control, Escapes::Direct)
    )
}

// The PNG `bytes` as kitty takes them, in chunks of 4096 base64 characters, the first with the
// `control` data, each passed on through `escapes`.
fn kitty_chunks(bytes: &[u8], control: &str, escapes: Escapes) -> String {
    let base64_str = to_base64_str(bytes);
    let chunks = base64_str.as_bytes().chunks(4096);
    let last = chunks.len().saturating_sub(1);
    let (start, esc, end) = passthrough_escapes(escapes);
    let mut s = String::new();
    for (i, chunk) in chunks.enumerate() {
        let control = if i == 0 { control } else { "" };
        let more = usize::from(i < last);
        let chunk = std::str::from_utf8(chunk).expect("base64 is ASCII");
        s.push_str(&format!(
            "{start}{esc}_G{control}m={more};{chunk}{esc}\\{end}"
        ));
    }
    s
}

// The width of a PNG in pixels, from its header.
fn png_width(bytes: &[u8]) -> u32 {
    bytes
        .get(16..20)
        .map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

// Crops the graph images (kitty, iTerm2) under what was drawn over them, like a popup: each is one
// escape sequence in its first cell drawing over the cells after it, which the terminal would
// draw on top of whatever covers them. A kitty image is cut to the columns before what covers it,
// its erase with it, an iTerm2 one, which can't be cut, is left out. The images of kitty's unicode
// placeholders are in each cell, so what covers them replaces them already. Returns the images
// drawn and those covered, see `DrawnImages`.
pub fn crop_covered_images(buf: &mut Buffer) -> DrawnImages {
    let mut images = DrawnImages::default();
    let area = *buf.area();
    for y in area.top()..area.bottom() {
        let mut x = area.left();
        while x < area.right() {
            let Some(width) = image_width(buf[(x, y)].symbol()) else {
                x += 1;
                continue;
            };
            let end = x.saturating_add(width).min(area.right());
            // the covered cells are no longer skipped, like the image's own
            let covered = (x + 1..end).find(|&c| buf[(c, y)].diff_option != CellDiffOption::Skip);
            match covered {
                None => images.shown.push((x, y, end - x)),
                Some(covered) => match kitty_crop(buf[(x, y)].symbol(), covered - x) {
                    Some(symbol) => {
                        buf[(x, y)].set_symbol(&symbol);
                        images.shown.push((x, y, covered - x));
                        images.covered.push((x, y, covered - x));
                    }
                    None => {
                        (x..covered).for_each(|c| buf[(c, y)].reset());
                        images.covered.push((x, y, 0));
                    }
                },
            }
            x = end.max(x + 1);
        }
    }
    images
}

// The graph images of a frame, see `crop_covered_images`: where each is drawn, its first cell and
// its width once cropped; and those covered, cropped or left out (width 0).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DrawnImages {
    pub shown: Vec<(u16, u16, u16)>,
    pub covered: Vec<(u16, u16, u16)>,
}

impl ImageProtocol {
    // Whether the frame drawn with `now` after `before` must be drawn again on a cleared screen,
    // as the terminal would keep showing an image that isn't drawn again: one covered or no
    // longer covered, like by a popup, or one gone from where it was, like under a border moved
    // there. Kitty replaces the image of a row drawn where one was, of any width, as the rows
    // scroll (checked in kitty); an iTerm2 image, unchecked, is drawn again whenever one changes.
    pub fn needs_redraw(&self, before: &DrawnImages, now: &DrawnImages) -> bool {
        match self {
            ImageProtocol::Kitty => {
                let starts: FxHashSet<(u16, u16)> =
                    now.shown.iter().map(|&(x, y, _)| (x, y)).collect();
                before.covered != now.covered
                    || before
                        .shown
                        .iter()
                        .any(|&(x, y, _)| !starts.contains(&(x, y)))
            }
            ImageProtocol::Iterm2 | ImageProtocol::KittyUnicode(_) => before != now,
        }
    }
}

// Whether the cell is part of a graph image, whose style isn't to be changed: a placeholder's color
// is the number of its image.
pub fn is_image_cell(cell: &ratatui::buffer::Cell) -> bool {
    cell.diff_option == CellDiffOption::Skip
        || cell.symbol().starts_with(KITTY_PLACEHOLDER)
        || image_width(cell.symbol()).is_some()
}

// The width in cells of the image a kitty or iTerm2 escape sequence displays, from the erase in
// front of it (see `prepare_image`); None for other text.
fn image_width(symbol: &str) -> Option<u16> {
    let (width, image) = symbol.strip_prefix("\x1b[")?.split_once('X')?;
    let shown = image.starts_with("\x1b_G") || image.starts_with("\x1b]1337;File=");
    shown.then(|| width.parse().ok())?
}

// The value of `key` in the control data of kitty's displaying escape sequence ("a=T,...").
fn kitty_param(symbol: &str, key: &str) -> Option<u32> {
    let start = symbol.find("\x1b_Ga=T,")? + 3;
    let control = symbol[start..].split(';').next()?;
    control
        .split(',')
        .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))?
        .parse()
        .ok()
}

// The control data displaying a PNG in kitty over `columns` by `rows` cells, of its first
// `pixel_width` columns of pixels; `kitty_param` reads it back.
fn kitty_display_control(columns: u16, rows: u16, pixel_width: u32) -> String {
    format!("a=T,f=100,c={columns},r={rows},w={pixel_width},")
}

// A kitty image showing only its first `columns` cells, of the pixels in them, erasing only them;
// None for iTerm2.
fn kitty_crop(symbol: &str, columns: u16) -> Option<String> {
    let (_, image) = symbol.split_once('X')?;
    let c: u16 = kitty_param(symbol, "c")?.try_into().ok()?;
    let r: u16 = kitty_param(symbol, "r")?.try_into().ok()?;
    let w = kitty_param(symbol, "w")?;
    let cropped_w = w * u32::from(columns) / u32::from(c.max(1));
    let image = image.replacen(
        &kitty_display_control(c, r, w),
        &kitty_display_control(columns, r, cropped_w),
        1,
    );
    Some(format!("\x1b[{columns}X{image}"))
}

fn kitty_unicode_prepare(
    bytes: &[u8],
    cell_width: usize,
    image_id: u32,
    escapes: Escapes,
) -> PreparedImage {
    let mut cells = Vec::with_capacity(cell_width);
    let upload_symbol = kitty_unicode_encode(bytes, cell_width, 1, image_id, escapes);
    let foreground = Color::Rgb(
        ((image_id >> 16) & 0xff) as u8,
        ((image_id >> 8) & 0xff) as u8,
        (image_id & 0xff) as u8,
    );
    let image_id_msb = ((image_id >> 24) & 0xff) as usize;

    // a placeholder names its column by a diacritic, of which there are so many: a wider image
    // shows its first columns, cut on the right like a graph wider than the panel; it used to panic
    for column in 0..cell_width.min(ROW_COLUMN_DIACRITICS.len()) {
        let symbol = [
            KITTY_PLACEHOLDER,
            row_column_diacritic(0),
            row_column_diacritic(column),
            row_column_diacritic(image_id_msb),
        ]
        .into_iter()
        .collect();

        cells.push(PreparedImageCell {
            symbol,
            style: Style::default().fg(foreground),
            diff_option: CellDiffOption::ForcedWidth(NonZeroU16::MIN),
        });
    }

    PreparedImage {
        cells,
        upload_data: Some(upload_symbol),
    }
}

fn kitty_unicode_encode(
    bytes: &[u8],
    cell_width: usize,
    cell_height: usize,
    image_id: u32,
    escapes: Escapes,
) -> String {
    let control = format!("a=T,f=100,U=1,q=2,i={image_id},c={cell_width},r={cell_height},");
    kitty_chunks(bytes, &control, escapes)
}

fn row_column_diacritic(index: usize) -> char {
    ROW_COLUMN_DIACRITICS[index]
}

fn kitty_clear_line(y: u16) {
    let y = y + 1; // 1-based
    print!("\x1b_Ga=d,d=Y,y={y};\x1b\\");
}

fn kitty_clear() {
    print!("\x1b_Ga=d,d=A;\x1b\\");
}

fn kitty_unicode_delete_image_encode(image_id: u32, escapes: Escapes) -> String {
    let (start, esc, end) = passthrough_escapes(escapes);
    format!("{start}{esc}_Ga=d,d=I,i={image_id}{esc}\\{end}")
}

fn passthrough_escapes(escapes: Escapes) -> (&'static str, &'static str, &'static str) {
    match escapes {
        Escapes::Tmux => ("\x1bPtmux;", "\x1b\x1b", "\x1b\\"),
        Escapes::Direct => ("", "\x1b", ""),
    }
}

#[cfg(test)]
mod tests {
    use ratatui::layout::Rect;

    use super::*;

    // A graph wider than the columns kitty's placeholders can name is cut, not a panic.
    #[test]
    fn test_kitty_unicode_wider_than_its_columns() {
        let image = ImageProtocol::KittyUnicode(Escapes::Tmux).prepare_image(&[0; 32], 400, 1);
        assert_eq!(image.cells().len(), ROW_COLUMN_DIACRITICS.len());
    }

    // A row image 10 cells wide at the left of a buffer of 20; `cover` cells from x=6 drawn over it.
    // The buffer, and the images drawn.
    fn covered(protocol: ImageProtocol, cover: bool) -> (Buffer, DrawnImages) {
        // a PNG header, its width (40 pixels) where a PNG has it
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend(40u32.to_be_bytes());
        png.extend([0; 8]);
        let image = protocol.prepare_image(&png, 10, 1);
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 1));
        for (x, cell) in image.cells().iter().enumerate() {
            let buf_cell = &mut buf[(x as u16, 0)];
            buf_cell.set_symbol(cell.symbol());
            buf_cell.set_diff_option(cell.diff_option());
        }
        if cover {
            // like a popup: cleared, then drawn
            for x in 6..12 {
                buf[(x, 0)].reset();
                buf[(x, 0)].set_symbol("│");
            }
        }
        let images = crop_covered_images(&mut buf);
        (buf, images)
    }

    // Kitty draws a row's image over the one there, so images scrolling, of other widths, need no
    // redraw; one gone, or covered, does. Every frame of a scroll was drawn twice.
    #[test]
    fn test_redraw_only_for_images_gone_or_covered() {
        let images = |shown: &[(u16, u16, u16)], covered: &[(u16, u16, u16)]| DrawnImages {
            shown: shown.to_vec(),
            covered: covered.to_vec(),
        };
        let before = images(&[(0, 0, 2), (0, 1, 4)], &[]);
        let kitty = ImageProtocol::Kitty;
        assert!(!kitty.needs_redraw(&before, &images(&[(0, 0, 4), (0, 1, 2)], &[])));
        assert!(kitty.needs_redraw(&before, &images(&[(0, 0, 4)], &[])));
        assert!(kitty.needs_redraw(&before, &images(&[(0, 0, 2), (0, 1, 1)], &[(0, 1, 1)])));
        // an iTerm2 image, unchecked, on any change
        let iterm2 = ImageProtocol::Iterm2;
        assert!(iterm2.needs_redraw(&before, &images(&[(0, 0, 4), (0, 1, 2)], &[])));
        assert!(!iterm2.needs_redraw(&before, &before));
    }

    #[test]
    fn test_crop_covered_images() {
        // the kitty image shows its first 6 cells, of the pixels in them
        let (buf, images) = covered(ImageProtocol::Kitty, true);
        // with the 6 cells under it erased first
        let symbol = buf[(0, 0)].symbol();
        assert!(symbol.starts_with("\x1b[6X\x1b_G"), "{symbol:?}");
        assert!(
            symbol.contains(&kitty_display_control(6, 1, 24)),
            "{symbol}"
        );
        assert_eq!(buf[(6, 0)].symbol(), "│");
        assert_eq!(
            (images.shown, images.covered),
            (vec![(0, 0, 6)], vec![(0, 0, 6)])
        );

        // uncovered, it stays whole, erasing its 10 cells
        let (buf, images) = covered(ImageProtocol::Kitty, false);
        let symbol = buf[(0, 0)].symbol();
        assert!(symbol.starts_with("\x1b[10X\x1b_G"), "{symbol:?}");
        assert!(symbol.contains(&kitty_display_control(10, 1, 40)));
        assert_eq!((images.shown, images.covered), (vec![(0, 0, 10)], vec![]));

        // an iTerm2 image can't be cut, it is left out
        let (buf, images) = covered(ImageProtocol::Iterm2, true);
        assert_eq!(buf[(0, 0)].symbol(), " ");
        assert_eq!(buf[(5, 0)].diff_option, CellDiffOption::None);
        assert_eq!((images.shown, images.covered), (vec![], vec![(0, 0, 0)]));
        let (buf, images) = covered(ImageProtocol::Iterm2, false);
        assert!(buf[(0, 0)].symbol().starts_with("\x1b[10X\x1b]1337;File="));
        assert_eq!((images.shown, images.covered), (vec![(0, 0, 10)], vec![]));

        // what is written is read back, wide images too
        let symbol = format!(
            "\x1b[3X\x1b_G{}m=0;AAAA\x1b\\",
            kitty_display_control(3, 1, 70_000)
        );
        assert_eq!(kitty_param(&symbol, "w"), Some(70_000));
        assert_eq!(image_width(&symbol), Some(3));
    }
}
