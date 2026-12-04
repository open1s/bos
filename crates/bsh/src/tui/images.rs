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

use std::io::Cursor;
use std::path::{Path, PathBuf};

use crate::runtime::contract::{
    ImageAttachment, ImageRef, MAX_IMAGE_BYTES, MAX_MESSAGE_IMAGE_BYTES, MAX_MESSAGE_IMAGES,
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

    #[test]
    fn the_size_label_reads_like_the_windows() {
        assert_eq!(size_label(0), "0 B");
        assert_eq!(size_label(1023), "1023 B");
        assert_eq!(size_label(1024), "1.0 kB");
        assert_eq!(size_label(20 * 1024 * 1024), "20.0 MB");
    }
}
