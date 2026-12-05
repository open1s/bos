//! Pictures a terminal can hand a turn.
//!
//! A window pastes the clipboard's picture straight into its composer. A
//! terminal never receives one that way: bracketed paste carries text, and the
//! pasteboard belongs to another application. So the terminal takes the three
//! ways a reader can hand it a picture, and all three end in the same
//! [`ImageAttachment`] the window's paste produces - one turn, one request
//! block, whichever interface typed it:
//!
//! - `Ctrl-V` reads the native clipboard. That is exactly what the window's
//!   paste does, on the machine the terminal runs on; over SSH the pasteboard
//!   is the remote one, and the status line says what was found there rather
//!   than pretending.
//! - A pasted path is what dragging a file into a terminal produces, and it
//!   attaches the picture the window's drop target would have attached.
//! - `/attach <path>` names one outright, the way the window's attach control
//!   does.
//!
//! The Host re-checks every ceiling here (see `Core::admit_images`): these are
//! the composer's, so a refusal is drawn in the status row as the reader picks
//! the picture rather than reported after a turn was already sent.
//!
//! Opening one of those rows is a picture the reader looks at, and a half block
//! paints two pixels per cell. Where the terminal speaks a graphics protocol of
//! its own - Kitty, iTerm2's inline images, Sixel - the picture is painted with
//! that instead, from the same decoded pixels (see [`Graphics`]). The half
//! blocks stay, as what a terminal with no protocol of its own gets: a picture
//! is always shown, never a line saying one exists.

use std::io::Cursor;
use std::path::{Path, PathBuf};

use base64::Engine;
use ratatui::Frame;
use ratatui::layout::{Rect, Size};
use ratatui::style::{Color, Style};
use ratatui::text::Span;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::Protocol;
use ratatui_image::{FilterType, Resize};

use crate::runtime::contract::{
    ImageAttachment, ImageRef, MAX_IMAGE_BYTES, MAX_MESSAGE_IMAGE_BYTES, MAX_MESSAGE_IMAGES,
    extension_of,
};
use crate::state::{base64_encode, image_mime};
use crate::tui::app::truncate;
// `cells` is only needed by the test-side width check below, so the non-test
// build does not import it.
#[cfg(test)]
use crate::tui::app::cells;

/// The most attachment rows the composer shows before folding the rest.
///
/// The rail sits inside the composer card, whose height the frame is told by
/// this module: three pictures plus one folded row is a draft a reader can
/// still read above the words they are typing.
pub(crate) const RAIL_ROWS: usize = 3;

/// One picture from a file the reader named or dropped.
///
/// The MIME type comes from the extension, through the same table the window's
/// picker and drop target read, so a file the window would attach is a file
/// this attaches. Reading is bounded by the byte ceiling *before* it is read:
/// a huge file named `.png` would otherwise be loaded to learn it is too big.
pub(crate) fn from_path(path: &Path) -> Result<ImageAttachment, String> {
    let mime = image_mime(path).ok_or_else(|| {
        format!(
            "`{}` is not a png, jpeg, webp or gif picture",
            path.display()
        )
    })?;
    let metadata = std::fs::metadata(path)
        .map_err(|error| format!("`{}` cannot be read: {error}", path.display()))?;
    if metadata.len() as usize > MAX_IMAGE_BYTES {
        return Err(format!(
            "`{}` is {} bytes; one picture carries at most {MAX_IMAGE_BYTES}",
            path.display(),
            metadata.len()
        ));
    }
    let bytes = std::fs::read(path)
        .map_err(|error| format!("`{}` cannot be read: {error}", path.display()))?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .ok_or_else(|| format!("`{}` has no file name", path.display()))?;
    build(&name, mime, &bytes)
}

/// One picture from an RGBA raster, which is what a clipboard hands over.
///
/// A pasteboard gives pixels, not a file: every platform's clipboard API
/// returns decoded RGBA, whatever format the source was. PNG is the form a
/// provider decodes that carries them losslessly, and it is the name a pasted
/// picture gets in the window too (`image.png`).
pub(crate) fn from_rgba(width: usize, height: usize, bytes: &[u8]) -> Option<ImageAttachment> {
    if width == 0 || height == 0 || bytes.len() < width * height * 4 {
        return None;
    }
    let raster = image::RgbaImage::from_raw(width as u32, height as u32, bytes.to_vec())?;
    let mut png = Cursor::new(Vec::new());
    raster.write_to(&mut png, image::ImageFormat::Png).ok()?;
    build("image.png", "image/png", &png.into_inner()).ok()
}

/// One picture from the native clipboard, or `None` when it holds none.
///
/// A clipboard that cannot be opened at all - a Linux session with no display,
/// a headless server reached over SSH - is the same answer as an empty one:
/// there is no picture to attach, and the caller says so.
pub(crate) fn clipboard() -> Option<ImageAttachment> {
    let mut clipboard = arboard::Clipboard::new().ok()?;
    let image = clipboard.get_image().ok()?;
    from_rgba(image.width, image.height, &image.bytes)
}

/// Add one picture to a draft, or say why the draft cannot carry it.
///
/// The ceilings are the window's own (`maxImagesPerMessage` and
/// `maxImageBytes`), applied here so the refusal is immediate; the Host asks
/// the same questions before it journals a turn, and a client that skipped
/// this one would still be refused there.
pub(crate) fn attach(
    draft: &mut Vec<ImageAttachment>,
    image: ImageAttachment,
) -> Result<(), String> {
    if !image.is_well_formed() {
        return Err(format!(
            "`{}` is not a picture bsh sends: a file name and a png, jpeg, webp or gif payload are required",
            image.name
        ));
    }
    if draft.len() >= MAX_MESSAGE_IMAGES {
        return Err(format!(
            "a message carries at most {MAX_MESSAGE_IMAGES} pictures; {} are attached",
            draft.len()
        ));
    }
    if image.decoded_len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "`{}` is {} bytes; one picture carries at most {MAX_IMAGE_BYTES}",
            image.name,
            image.decoded_len()
        ));
    }
    let encoded: usize = draft
        .iter()
        .map(|attached| attached.base64.len())
        .sum::<usize>()
        .saturating_add(image.base64.len());
    if encoded > MAX_MESSAGE_IMAGE_BYTES {
        return Err(format!(
            "the pictures would total {encoded} encoded bytes; one message carries at most {MAX_MESSAGE_IMAGE_BYTES}"
        ));
    }
    draft.push(image);
    Ok(())
}

/// Split one pasted block into the pictures it names and the text that stays
/// text.
///
/// A file dragged into a terminal is pasted as its path, one per line, and a
/// shell's own `ls -1` reads the same. Quoting and the backslash a shell
/// escapes a space with are both accepted, because that is how the same path
/// arrives from a window's drop and from a copied shell line. A line is
/// consumed only when every name on it is an existing picture file: a sentence
/// that merely mentions a path is pasted exactly as it was, so a copied
/// paragraph never loses its words to an attachment.
pub(crate) fn split_paste(text: &str) -> (Vec<PathBuf>, String) {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut kept: Vec<&str> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            kept.push(line);
            continue;
        }
        // A path with spaces is one line, so the whole line is tried first; a
        // line that names several files is then split into tokens.
        if let Some(path) = existing_picture(trimmed) {
            push_unique(&mut found, path);
            continue;
        }
        let candidates = tokens(trimmed);
        let mut all = !candidates.is_empty();
        let mut named = Vec::new();
        for token in &candidates {
            match existing_picture(token) {
                Some(path) => named.push(path),
                None => {
                    all = false;
                    break;
                }
            }
        }
        if all {
            for path in named {
                push_unique(&mut found, path);
            }
        } else {
            kept.push(line);
        }
    }
    (found, kept.join("\n"))
}

/// The labels the attachment rail draws, folded to [`RAIL_ROWS`].
pub(crate) fn rail_rows(images: &[ImageAttachment], width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for image in images.iter().take(RAIL_ROWS) {
        rows.push(truncate(
            &rail_line(&image.name, image.decoded_len() as u64),
            width,
        ));
    }
    let folded = images.len().saturating_sub(RAIL_ROWS);
    if folded > 0 {
        rows.push(truncate(
            &format!("▣ +{folded} more attached; Enter sends the whole set"),
            width,
        ));
    }
    rows
}

/// The rows one stored turn draws for the pictures it carried.
///
/// Drawn above the words, the way the window puts its attachment row above the
/// bubble: the picture is what the turn opened with, and the prompt reads
/// under it.
pub(crate) fn turn_rows(images: &[ImageRef], width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for image in images.iter().take(RAIL_ROWS) {
        rows.push(truncate(&rail_line(&image.name, image.bytes), width));
    }
    let folded = images.len().saturating_sub(RAIL_ROWS);
    if folded > 0 {
        rows.push(truncate(&format!("▣ +{folded} more"), width));
    }
    rows
}

/// The most pixels a preview keeps in either direction.
///
/// A picture is reduced once, when it is read, and every frame paints that
/// reduction: a twelve-megapixel photograph decoded again on each keystroke
/// would make one open picture the slowest thing in the terminal.
///
/// The bound is high enough that what is kept out-resolves the widest card a
/// terminal can show: a picture reduced to a thumbnail first and to the card
/// second has lost the detail the card was wide enough to paint, and that
/// twice-reduced picture is the vague smear this constant exists to prevent.
///
/// It is measured in the terminal's pixels, not in cells: a card 160 cells
/// across on a display whose cell is 18 pixels wide asks for 2880 pixels, and a
/// screenshot is taken at that size on the display it was taken from. Keeping
/// fewer is what makes an opened screenshot read as a blur, and keeping the
/// source's own resolution costs a buffer while one picture is open and
/// nothing at all once it is closed.
const PREVIEW_PIXELS: (u32, u32) = (2880, 2560);

/// The most cell rows one preview paints.
///
/// A picture taller than this is fitted to it: the reader asked to see the
/// picture, not to scroll a column of half blocks down to its bottom. The bound
/// is set by the tallest frame a card is ever opened in rather than by taste,
/// because a preview cut short of the room it was given is a smaller picture
/// for no reason.
pub(crate) const PREVIEW_ROWS: usize = 64;

/// The cell a true-colour preview paints with: one glyph, two pixels.
const HALF_BLOCK: char = '▀';

/// The shades a terminal without true colour reads a picture as, darkest
/// first. Every one of them is a print a mono profile already accepts.
const SHADES: [char; 10] = [' ', '.', ':', '-', '=', '+', '*', '#', '%', '@'];

/// One picture read and reduced to what a terminal row can paint.
///
/// A transcript carries the name and the size of a turn's pictures and never
/// the bytes, so a reader who opens one row asks the Host for that picture and
/// this is the answer: the pixels a preview paints, plus the facts its caption
/// states.
pub(crate) struct Preview {
    /// The file name the attachment row drew.
    pub(crate) name: String,
    /// `image/png · 1.5 kB · 512x288`, what the caption states.
    pub(crate) facts: String,
    /// The pixels themselves, no bigger than any preview ever asks for.
    raster: image::RgbaImage,
}

impl Preview {
    /// Read one stored `data:` URL - the form a turn's picture is kept in.
    pub(crate) fn from_data_url(url: &str) -> Result<Self, String> {
        let rest = url
            .strip_prefix("data:")
            .ok_or_else(|| "the stored row holds no picture".to_string())?;
        let (mime, payload) = rest
            .split_once(";base64,")
            .ok_or_else(|| "the stored picture is not base64".to_string())?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .map_err(|error| format!("the stored picture is not base64: {error}"))?;
        Self::from_bytes(&format!("image.{}", extension_of(mime)), mime, &bytes)
    }

    /// Read one attachment's bytes - the form a draft's picture is held in.
    pub(crate) fn from_attachment(image: &ImageAttachment) -> Result<Self, String> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&image.base64)
            .map_err(|error| format!("`{}` is not base64: {error}", image.name))?;
        Self::from_bytes(&image.name, &image.mime, &bytes)
    }

    /// Read one picture's bytes, reduced to the biggest a preview paints.
    fn from_bytes(name: &str, mime: &str, bytes: &[u8]) -> Result<Self, String> {
        let decoded = image::load_from_memory(bytes)
            .map_err(|error| format!("`{name}` cannot be decoded: {error}"))?;
        let raster = decoded.to_rgba8();
        let (width, height) = (raster.width(), raster.height());
        Ok(Self {
            name: name.to_string(),
            facts: format!(
                "{mime} · {} · {width}x{height}",
                size_label(bytes.len() as u64)
            ),
            raster: reduced(&raster, PREVIEW_PIXELS.0, PREVIEW_PIXELS.1),
        })
    }

    /// The rows a preview paints at this width.
    ///
    /// One cell carries two pixels: the upper half block paints the upper pixel
    /// in the cell's foreground and the lower one in its background, which is
    /// what lets a picture of a few hundred pixels fit a terminal at all. A
    /// terminal that takes no twenty-four-bit colour gets the same picture as a
    /// ramp of shades, so the preview still shows the photograph rather than a
    /// line that says one exists.
    ///
    /// Each row comes with the spans that paint it, so the caller can hand the
    /// row to the frame with its inks already chosen.
    pub(crate) fn rows(
        &self,
        width: usize,
        max_rows: usize,
        true_colour: bool,
    ) -> Vec<(String, Vec<Span<'static>>)> {
        let (wide, high) = fit(
            self.raster.width(),
            self.raster.height(),
            width.max(1),
            max_rows.max(1),
        );
        let painted = if wide == self.raster.width() && high == self.raster.height() {
            self.raster.clone()
        } else {
            // The last reduction decides how crisp the picture reads, so it
            // keeps the edges a screenshot is made of: a triangle filter
            // averages them away, and a menu painted in grey on grey is exactly
            // the detail it loses first.
            image::imageops::resize(
                &self.raster,
                wide,
                high,
                image::imageops::FilterType::Lanczos3,
            )
        };
        let rows = painted.height().div_ceil(2);
        let mut out = Vec::with_capacity(rows as usize);
        for row in 0..rows {
            let upper = row.saturating_mul(2);
            let lower = upper + 1;
            let mut text = String::with_capacity(painted.width() as usize);
            let mut spans = Vec::with_capacity(painted.width() as usize);
            for column in 0..painted.width() {
                let top = *painted.get_pixel(column, upper.min(painted.height() - 1));
                let under = (lower < painted.height()).then(|| *painted.get_pixel(column, lower));
                if true_colour {
                    let ink = match under {
                        Some(under) => Style::default().fg(colour(top)).bg(colour(under)),
                        None => Style::default().fg(colour(top)),
                    };
                    text.push(HALF_BLOCK);
                    spans.push(Span::styled(HALF_BLOCK.to_string(), ink));
                } else {
                    let shade = shade(top, under);
                    text.push(shade);
                    spans.push(Span::styled(shade.to_string(), Style::default()));
                }
            }
            out.push((text, spans));
        }
        out
    }

    /// The pixels as the image crate's own buffer, which is what the terminal's
    /// own protocols resize and encode.
    pub(crate) fn dynamic(&self) -> image::DynamicImage {
        image::DynamicImage::ImageRgba8(self.raster.clone())
    }
}

/// The terminal's own way of painting a picture, asked once on the way in.
///
/// A half block paints two pixels per cell, and that is the whole of what a
/// terminal that speaks no graphics protocol can show. Kitty's graphics
/// protocol, iTerm2's inline images and Sixel paint the picture's own pixels,
/// which is the difference between an opened screenshot a reader can read and a
/// smear of shapes. Which one this terminal gets is answered once: the query
/// reads the terminal's reply from the standard input the keys come from, so it
/// runs before the event loop reads a key, and it is never repeated - a query
/// per picture would eat a keystroke.
pub(crate) struct Graphics {
    picker: Picker,
}

impl Graphics {
    /// The terminal as it answers now.
    ///
    /// A terminal that answers nothing - a pipe, an emulator that ignores the
    /// probe - is the half-block painter rather than an error: the picture is
    /// still shown, just as characters. The query itself gives up on its own
    /// timeout, and every terminal answers the device status report it starts
    /// with, so this does not stall a launch.
    pub(crate) fn detect() -> Self {
        Self {
            picker: Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks()),
        }
    }

    /// A painter that never speaks to the terminal: what a test builds.
    pub(crate) fn halfblocks() -> Self {
        Self {
            picker: Picker::halfblocks(),
        }
    }

    /// The Kitty painters' answer without a terminal to ask.
    ///
    /// Forced rather than probed, because a test has no terminal to answer the
    /// query: what is under test is what a protocol-enabled terminal receives,
    /// not what this machine happens to speak.
    #[cfg(test)]
    pub(crate) fn kitty() -> Self {
        let mut picker = Picker::halfblocks();
        picker.set_protocol_type(ProtocolType::Kitty);
        Self { picker }
    }

    /// Whether the terminal paints a picture's pixels rather than its shades.
    pub(crate) fn paints(&self) -> bool {
        self.picker.protocol_type() != ProtocolType::Halfblocks
    }

    /// One picture encoded for the terminal, fitted inside `room` cells.
    ///
    /// `None` where the terminal has no protocol of its own: the caller then
    /// paints the picture as half blocks, so there is one path per kind of
    /// terminal rather than two pictures on screen at once.
    ///
    /// The fit keeps the edges a screenshot is made of, for the same reason the
    /// last reduction above does: a triangle filter averages them away, and a
    /// menu painted in grey on grey is the detail it loses first.
    pub(crate) fn encode(&self, picture: &Preview, room: Size) -> Option<Painted> {
        if !self.paints() || room.width == 0 || room.height == 0 {
            return None;
        }
        let protocol = self
            .picker
            .new_protocol(
                picture.dynamic(),
                room,
                Resize::Fit(Some(FilterType::Lanczos3)),
            )
            .ok()?;
        Some(Painted {
            area: Rect::ZERO,
            size: protocol.size(),
            protocol,
        })
    }
}

/// One picture encoded for the terminal, and the cells it paints.
///
/// Held by the open picture rather than rebuilt per frame: the Kitty protocol
/// transmits its bytes once and paints placeholders after that, and a picture
/// re-encoded on every frame would make one open screenshot the slowest thing
/// in the terminal. The cells are kept beside the protocol so the card can be
/// laid out around them without decoding anything.
pub(crate) struct Painted {
    /// Where the frame put it, in frame cells; zero where it painted nothing.
    pub(crate) area: Rect,
    /// The cells the picture covers.
    size: Size,
    /// The bytes, and the escape sequences that paint them.
    protocol: Protocol,
}

impl Painted {
    /// The cells the picture covers, which is the body the card leaves it.
    pub(crate) fn size(&self) -> Size {
        self.size
    }
}

/// Paint one encoded picture where the frame already drew its card.
///
/// The frame draws the card's words and leaves its body blank; this puts the
/// picture in that body. A zero area is a card that did not fit the frame, and
/// the widget draws nothing for it.
pub(crate) fn paint(frame: &mut Frame, painted: &Painted) {
    frame.render_widget(ratatui_image::Image::new(&painted.protocol), painted.area);
}

/// The pixel size a picture is painted at, fitted inside `width` cells and
/// `max_rows` cell rows.
///
/// A cell is twice as tall as it is wide, so a picture of `w` by `h` pixels
/// needs `w` by `h / 2` cells: the fit picks the widest that still closes
/// inside the depth the reader has, and never upsamples past the picture's own
/// resolution.
fn fit(width: u32, height: u32, cells: usize, max_rows: usize) -> (u32, u32) {
    let (width, height) = (width.max(1), height.max(1));
    let mut wide = (cells as u32).min(width);
    let mut high = (u64::from(wide) * u64::from(height) / u64::from(width)).max(2) as u32;
    if (high.div_ceil(2) as usize) > max_rows {
        high = (max_rows as u32).saturating_mul(2).max(2);
        wide = (u64::from(high) * u64::from(width) / u64::from(height)).max(1) as u32;
    }
    (wide, high)
}

/// One raster reduced inside a pixel bound, keeping its aspect.
fn reduced(raster: &image::RgbaImage, max_width: u32, max_height: u32) -> image::RgbaImage {
    let (width, height) = (raster.width().max(1), raster.height().max(1));
    let scale =
        (f64::from(max_width) / f64::from(width)).min(f64::from(max_height) / f64::from(height));
    if scale >= 1.0 {
        return raster.clone();
    }
    let wide = ((f64::from(width) * scale).round() as u32).max(1);
    let high = ((f64::from(height) * scale).round() as u32).max(1);
    image::imageops::resize(raster, wide, high, image::imageops::FilterType::Lanczos3)
}

/// One pixel's own colour, the ink a cell paints it with.
fn colour(pixel: image::Rgba<u8>) -> Color {
    Color::Rgb(pixel[0], pixel[1], pixel[2])
}

/// One cell's shade on a terminal without true colour: the mean brightness of
/// the two pixels it stands for, on the ramp a mono profile can print.
fn shade(top: image::Rgba<u8>, under: Option<image::Rgba<u8>>) -> char {
    let brightness = |pixel: image::Rgba<u8>| {
        0.299 * f64::from(pixel[0]) + 0.587 * f64::from(pixel[1]) + 0.114 * f64::from(pixel[2])
    };
    let level = match under {
        Some(under) => (brightness(top) + brightness(under)) / 2.0,
        None => brightness(top),
    };
    let slot = ((level / 256.0) * SHADES.len() as f64) as usize;
    SHADES[slot.min(SHADES.len() - 1)]
}

/// One attachment row's text, the name then its size.
fn rail_line(name: &str, bytes: u64) -> String {
    format!("▣ {name} · {}", size_label(bytes))
}

/// A byte count the way a row label spells it.
///
/// Binary units, one decimal: the number a reader compares against the
/// composer's ceiling when a picture is refused, and the one the window's
/// tile prints.
fn size_label(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} kB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// The attachment one line names, when the line is exactly a picture file.
fn existing_picture(raw: &str) -> Option<PathBuf> {
    let path = normalised_path(raw)?;
    if !path.is_file() || image_mime(&path).is_none() {
        return None;
    }
    Some(path)
}

/// Turn one pasted token into a path: unquoted, unescaped, without its `file:`
/// scheme and with its home directory spelled out.
fn normalised_path(raw: &str) -> Option<PathBuf> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    // The slice pattern needs two bytes, so a lone quote is a name rather than
    // an opening one: `&text[1..0]` would panic on the single-character line a
    // reader pastes by accident.
    let unquoted = match text.as_bytes() {
        [first, .., last] if first == last && (*first == b'\'' || *first == b'"') => {
            &text[1..text.len() - 1]
        }
        _ => text,
    };
    let text = unquoted.strip_prefix("file://").unwrap_or(unquoted);
    let text = percent_decoded(text);
    let text = unescaped(&text);
    if text.is_empty() {
        return None;
    }
    Some(PathBuf::from(shellexpand::tilde(&text).to_string()))
}

/// The tokens of one line, split where a shell would split them and keeping
/// quoted and escaped spaces in the token they belong to.
fn tokens(line: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for character in line.chars() {
        if escaped {
            current.push('\\');
            current.push(character);
            escaped = false;
            continue;
        }
        match character {
            '\\' if quote != Some('\'') => escaped = true,
            '\'' | '"' => match quote {
                Some(open) if open == character => {
                    current.push(character);
                    quote = None;
                }
                Some(_) => current.push(character),
                None => {
                    current.push(character);
                    quote = Some(character);
                }
            },
            ' ' | '\t' if quote.is_none() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(character),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// The text with `%XX` escapes decoded, which is how a copied browser URL
/// spells a space; anything that is not an escape stays as it was.
///
/// The escapes are decoded into bytes and read back as UTF-8, because a path
/// is UTF-8: reading each byte as its own character would turn `caf%C3%A9`
/// into `cafÃ©` and name a file that does not exist. A sequence that is not
/// valid UTF-8 is kept with the replacement character rather than dropped.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2]))
        {
            decoded.push(high * 16 + low);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(decoded)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

/// One hexadecimal digit's value, for [`percent_decoded`].
fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// The text with a shell's backslashes removed: `My\ Shot.png` is one name.
fn unescaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut escaped = false;
    for character in text.chars() {
        if escaped {
            out.push(character);
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else {
            out.push(character);
        }
    }
    if escaped {
        out.push('\\');
    }
    out
}

/// Push `path` unless the same file is already listed, so a paste of the same
/// name twice attaches one picture.
fn push_unique(found: &mut Vec<PathBuf>, path: PathBuf) {
    let resolved = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    let known = found.iter().any(|existing| {
        existing == &path || std::fs::canonicalize(existing).is_ok_and(|one| one == resolved)
    });
    if !known {
        found.push(path);
    }
}

/// The attachment one named file builds, or why its bytes cannot be sent.
fn build(name: &str, mime: &str, bytes: &[u8]) -> Result<ImageAttachment, String> {
    if bytes.is_empty() {
        return Err(format!("`{name}` is empty"));
    }
    Ok(ImageAttachment {
        name: name.to_string(),
        mime: mime.to_string(),
        base64: base64_encode(bytes),
    })
}

/// The widest row a rail draw produced, in cells: the tests keep every label
/// inside the composer card by asking this.
#[cfg(test)]
fn row_width(rows: &[String]) -> usize {
    rows.iter().map(|row| cells(row)).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture file on disk: one 1x1 PNG a decoder would accept.
    fn png_at(dir: &Path, name: &str) -> PathBuf {
        let bytes: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, // signature
            0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, // IHDR
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, // 1x1
            0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, // RGBA
            0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, // IDAT
            0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, //
            0x0D, 0x0A, 0x2D, 0xB4, //
            0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("the fixture writes");
        path
    }

    #[test]
    fn a_picture_file_attaches_under_its_own_name_and_mime() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let path = png_at(dir.path(), "screen.png");
        let image = from_path(&path).expect("a png attaches");
        assert_eq!(image.name, "screen.png");
        assert_eq!(image.mime, "image/png");
        assert!(image.is_well_formed());
    }

    #[test]
    fn a_file_that_is_not_a_picture_is_named_as_such() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, b"words").expect("the fixture writes");
        let why = from_path(&path).expect_err("a text file is not a picture");
        assert!(why.contains("not a png"), "{why}");
    }

    #[test]
    fn the_draft_ceiling_is_the_windows() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let path = png_at(dir.path(), "shot.png");
        let image = from_path(&path).expect("a png attaches");
        let mut draft = vec![image.clone(); MAX_MESSAGE_IMAGES];
        let why = attach(&mut draft, image).expect_err("one more than the window carries");
        assert!(why.contains(&MAX_MESSAGE_IMAGES.to_string()), "{why}");
    }

    #[test]
    fn one_picture_larger_than_the_windows_ceiling_is_refused() {
        // Padding-free base64: three bytes per four characters. The payload has
        // to close on a four-character boundary, or it is refused for being
        // undecodable before its size is weighed at all.
        let len = (MAX_IMAGE_BYTES * 4 / 3 + 8).next_multiple_of(4);
        let image = ImageAttachment {
            name: "huge.png".to_string(),
            mime: "image/png".to_string(),
            base64: "A".repeat(len),
        };
        let mut draft = Vec::new();
        let why = attach(&mut draft, image).expect_err("larger than maxImageBytes");
        assert!(why.contains("carries at most"), "{why}");
        assert!(draft.is_empty(), "a refused picture is not queued");
    }

    #[test]
    fn a_clipboard_raster_becomes_a_png_attachment() {
        let bytes = [0u8, 0, 0, 255].repeat(4);
        let image = from_rgba(2, 2, &bytes).expect("a 2x2 raster encodes");
        assert_eq!(image.name, "image.png");
        assert_eq!(image.mime, "image/png");
        assert!(image.is_well_formed());
    }

    #[test]
    fn a_pasted_path_attaches_and_words_stay_words() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let path = png_at(dir.path(), "screen.png");
        assert_eq!(
            split_paste(&path.display().to_string()),
            (vec![path.clone()], String::new())
        );
        assert_eq!(
            split_paste("hello there"),
            (Vec::new(), "hello there".to_string()),
            "an ordinary paste names no picture"
        );
        assert_eq!(
            split_paste(&format!("see {}", path.display())),
            (Vec::new(), format!("see {}", path.display())),
            "a sentence that mentions a path is not a drag of that file"
        );
        assert_eq!(
            split_paste(&format!("look at this\n{}", path.display())),
            (vec![path.clone()], "look at this".to_string()),
            "the words on the other lines stay words"
        );
    }

    /// A pasted line that is one quote character is a name, not an opening
    /// quote: stripping it would slice `[1..0]` and take the frame down.
    #[test]
    fn a_lone_quote_is_a_name_rather_than_an_opening_one() {
        for line in ["'", "\"", "''", "'\"", "\"'"] {
            assert_eq!(
                split_paste(line),
                (Vec::new(), line.to_string()),
                "{line:?} names no picture and stays the text it was"
            );
        }
    }

    /// A percent escape is a byte, and a path is UTF-8: `caf%C3%A9.png` is one
    /// name, not the two characters each of its bytes would spell.
    #[test]
    fn a_percent_escape_decodes_the_bytes_a_path_is_written_in() {
        assert_eq!(percent_decoded("my%20shot.png"), "my shot.png");
        assert_eq!(percent_decoded("caf%C3%A9.png"), "café.png");
        assert_eq!(percent_decoded("100%25.png"), "100%.png");
        // An escape that is not valid UTF-8 is kept rather than dropped.
        assert_eq!(percent_decoded("%FF"), "\u{fffd}");
    }

    #[test]
    fn a_path_with_an_escaped_space_is_one_picture() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let path = png_at(dir.path(), "my shot.png");
        let escaped = path.display().to_string().replace(' ', "\\ ");
        assert_eq!(split_paste(&escaped), (vec![path.clone()], String::new()));
        assert_eq!(
            split_paste(&format!("\"{}\"", path.display())),
            (vec![path.clone()], String::new()),
            "a quoted path is the same picture"
        );
        assert_eq!(
            split_paste(&format!(
                "file://{}",
                path.display().to_string().replace(' ', "%20")
            )),
            (vec![path.clone()], String::new()),
            "a copied URL is the same picture"
        );
    }

    #[test]
    fn a_line_naming_several_pictures_attaches_all_of_them() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let first = png_at(dir.path(), "one.png");
        let second = png_at(dir.path(), "two.png");
        let line = format!("{} {}", first.display(), second.display());
        assert_eq!(
            split_paste(&line),
            (vec![first.clone(), second], String::new())
        );
        let twice = format!("{}\n{}", first.display(), first.display());
        assert_eq!(
            split_paste(&twice).0.len(),
            1,
            "the same file pasted twice is one picture"
        );
    }

    #[test]
    fn the_rail_shows_names_and_sizes_and_folds_the_rest() {
        let images: Vec<ImageAttachment> = (0..5)
            .map(|index| ImageAttachment {
                name: format!("shot-{index}.png"),
                mime: "image/png".to_string(),
                base64: "QUJD".to_string(),
            })
            .collect();
        let rows = rail_rows(&images, 60);
        assert_eq!(rows.len(), RAIL_ROWS + 1, "one folded row closes the rail");
        assert!(rows[0].contains("shot-0.png"));
        assert!(rows[0].contains('B'), "the size is on the row");
        assert!(rows.last().expect("a folded row").contains("+2 more"));
        let narrow = rail_rows(&images, 12);
        assert!(
            row_width(&narrow) <= 12,
            "a rail row stays inside the card: {narrow:?}"
        );
    }

    #[test]
    fn a_stored_turn_draws_a_row_per_picture() {
        let refs: Vec<ImageRef> = (0..2)
            .map(|index| ImageRef {
                name: format!("shot-{index}.png"),
                mime: "image/png".to_string(),
                bytes: 1536,
            })
            .collect();
        let rows = turn_rows(&refs, 40);
        assert_eq!(rows, vec!["▣ shot-0.png · 1.5 kB", "▣ shot-1.png · 1.5 kB"]);
    }

    /// The bytes of one PNG: `width` by `height`, one flat colour.
    fn png_of(width: u32, height: u32) -> Vec<u8> {
        let raster = image::RgbaImage::from_pixel(width, height, image::Rgba([40, 90, 160, 255]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(raster)
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .expect("the fixture encodes");
        bytes
    }

    #[test]
    fn a_stored_picture_opens_as_a_preview() {
        let url = format!("data:image/png;base64,{}", base64_encode(&png_of(30, 20)));
        let preview = Preview::from_data_url(&url).expect("a stored picture opens");
        assert_eq!(preview.name, "image.png");
        assert!(preview.facts.contains("image/png"), "{}", preview.facts);
        assert!(preview.facts.contains("30x20"), "{}", preview.facts);
        let rows = preview.rows(40, PREVIEW_ROWS, true);
        assert_eq!(rows.len(), 10, "twenty pixels paint ten double-pixel rows");
        for (text, spans) in &rows {
            assert_eq!(text.chars().count(), 30, "the picture keeps its width");
            assert_eq!(spans.len(), 30, "one span paints one cell");
        }
        assert_eq!(rows[0].0.chars().next(), Some(HALF_BLOCK));
    }

    #[test]
    fn a_draft_picture_folds_to_shades_without_true_colour() {
        let image = ImageAttachment {
            name: "screen.png".to_string(),
            mime: "image/png".to_string(),
            base64: base64_encode(&png_of(8, 8)),
        };
        let preview = Preview::from_attachment(&image).expect("a draft picture opens");
        assert_eq!(preview.name, "screen.png");
        let rows = preview.rows(40, PREVIEW_ROWS, false);
        assert_eq!(rows.len(), 4);
        for (text, spans) in &rows {
            assert_eq!(text.chars().count(), 8);
            assert!(text.chars().all(|c| SHADES.contains(&c)), "{text:?}");
            assert!(
                spans.iter().all(|span| span.style.fg.is_none()),
                "a mono terminal gets no ink"
            );
        }
    }

    #[test]
    fn a_preview_keeps_the_pixels_a_wide_card_paints() {
        // A screenshot given the room it needs is only as sharp as the pixels
        // kept for it: a source reduced to a thumbnail first and to the card
        // second is reduced twice, and that is the vague picture the preview
        // was too small to avoid.
        let image = ImageAttachment {
            name: "shot.png".to_string(),
            mime: "image/png".to_string(),
            base64: base64_encode(&png_of(2560, 1640)),
        };
        let preview = Preview::from_attachment(&image).expect("a screenshot opens");
        assert!(
            preview.raster.width() >= 2400,
            "{} pixels kept of 2560",
            preview.raster.width()
        );
        // A card 200 cells wide and 40 rows deep is filled to its depth, and
        // the picture is the widest that depth allows rather than the narrowest
        // the width allows.
        let rows = preview.rows(200, 40, true);
        assert_eq!(rows.len(), 40, "the preview fills the depth it is given");
        let wide = rows.iter().map(|(text, _)| cells(text)).max().unwrap_or(0);
        assert!(wide > 100, "a screenshot card {wide} cells wide");
    }

    #[test]
    fn a_screenshot_fills_the_card_in_the_terminals_own_pixels() {
        // What the reader means by "sharp": the pixels the terminal paints are
        // the card's pixels, not a thumbnail stretched over them. A 2560-wide
        // screenshot in a 160-cell card is painted more than a hundred cells
        // across and to the full depth - the size the source has, not the 960
        // pixels a half-block preview once kept.
        let image = ImageAttachment {
            name: "shot.png".to_string(),
            mime: "image/png".to_string(),
            base64: base64_encode(&png_of(2560, 1640)),
        };
        let preview = Preview::from_attachment(&image).expect("a screenshot opens");
        let painted = Graphics::kitty()
            .encode(&preview, Size::new(160, 40))
            .expect("a kitty terminal encodes its picture");
        let cells = painted.size();
        assert!(
            cells.width >= 100 && cells.height >= 30,
            "{cells:?} is a thumbnail, not the card"
        );
        assert!(
            cells.width <= 160 && cells.height <= 40,
            "{cells:?} overruns"
        );
    }

    #[test]
    fn a_tall_picture_fits_the_depth_it_is_given() {
        let image = ImageAttachment {
            name: "column.png".to_string(),
            mime: "image/png".to_string(),
            base64: base64_encode(&png_of(400, 800)),
        };
        let preview = Preview::from_attachment(&image).expect("a tall picture opens");
        let rows = preview.rows(120, 6, true);
        assert!(rows.len() <= 6, "{} rows deep", rows.len());
        assert!(
            rows.iter().all(|(text, _)| cells(text) <= 120),
            "a fitted picture stays inside its card"
        );
    }

    /// One picture, read the way the row's click reads it.
    fn tall_preview() -> Preview {
        let image = ImageAttachment {
            name: "shot.png".to_string(),
            mime: "image/png".to_string(),
            base64: base64_encode(&png_of(400, 800)),
        };
        Preview::from_attachment(&image).expect("a picture opens")
    }

    #[test]
    fn a_terminal_without_a_protocol_gets_the_half_blocks() {
        // The terminal is asked once, on the way in, and a terminal that answers
        // nothing - a pipe, an emulator that ignores the probe - is the
        // half-block painter rather than an error: the picture is still shown.
        let graphics = Graphics::halfblocks();
        assert!(!graphics.paints(), "half blocks are not a protocol");
        assert!(
            graphics
                .encode(&tall_preview(), Size::new(80, 40))
                .is_none(),
            "this card paints its picture, the terminal does not"
        );
    }

    #[test]
    fn an_encoded_picture_is_fitted_inside_the_body_it_is_given() {
        // The terminal's own protocol resizes a picture to whole cells, and an
        // encoding wider or deeper than the body would paint outside the card
        // that left room for it.
        let graphics = Graphics::kitty();
        assert!(graphics.paints(), "a Kitty terminal paints pixels");
        let painted = graphics
            .encode(&tall_preview(), Size::new(30, 12))
            .expect("a terminal with a protocol encodes its picture");
        let cells = painted.size();
        assert!(cells.width > 0 && cells.height > 0, "{cells:?} is empty");
        assert!(
            cells.width <= 30 && cells.height <= 12,
            "{cells:?} does not fit the body 30x12"
        );
        // The body starts unpainted: the frame places it once it knows where the
        // card landed.
        assert_eq!(painted.area, Rect::ZERO);
    }

    #[test]
    fn a_kitty_picture_puts_its_own_pixels_in_the_cells_it_was_given() {
        // The whole point of the protocol: a half block paints a `▀` shade per
        // cell, a terminal that speaks Kitty receives the picture's own bytes in
        // the cells the card left blank. This is the frame, so the symbols are
        // what the terminal gets.
        let mut painted = Graphics::kitty()
            .encode(&tall_preview(), Size::new(20, 8))
            .expect("a kitty terminal encodes its picture");
        let cells = painted.size();
        painted.area = Rect::new(3, 2, cells.width, cells.height);
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 20))
            .expect("a frame in memory");
        terminal
            .draw(|frame| paint(frame, &painted))
            .expect("the frame draws");
        let buffer = terminal.backend().buffer();
        let escaped = (painted.area.x..painted.area.x + cells.width)
            .flat_map(|x| (painted.area.y..painted.area.y + cells.height).map(move |y| (x, y)))
            .filter(|(x, y)| {
                buffer
                    .cell((*x, *y))
                    .is_some_and(|cell| cell.symbol().contains('\u{1b}'))
            })
            .count();
        assert!(
            escaped > 0,
            "the protocol's bytes land in the body: {:?}",
            painted.area
        );
        assert!(
            !buffer
                .content()
                .iter()
                .any(|cell| cell.symbol().contains('▀')),
            "the pixels are not shades"
        );
        // And nothing is painted outside the body the card left for it.
        assert!(
            buffer
                .content()
                .iter()
                .enumerate()
                .filter(|(_, cell)| cell.symbol().contains('\u{1b}'))
                .all(|(index, _)| {
                    let (x, y) = (index as u16 % 40, index as u16 / 40);
                    painted.area.contains(ratatui::layout::Position::new(x, y))
                }),
            "the picture stays inside {:?}",
            painted.area
        );
    }

    #[test]
    fn a_row_that_is_not_a_picture_says_why() {
        let why = match Preview::from_data_url("words") {
            Ok(_) => panic!("no data URL, no picture"),
            Err(why) => why,
        };
        assert!(why.contains("no picture"), "{why}");
    }

    #[test]
    fn the_size_label_reads_like_the_windows() {
        assert_eq!(size_label(0), "0 B");
        assert_eq!(size_label(1023), "1023 B");
        assert_eq!(size_label(1024), "1.0 kB");
        assert_eq!(size_label(20 * 1024 * 1024), "20.0 MB");
    }
}
