//! A DOCX's pictures: only an embedded PNG or JPEG is shown, checked by its
//! magic bytes and its own header, and served later as the part's verified
//! bytes (docs/guidelines/text.md T7; docs/guidelines/envelopes.md E1–E3;
//! docs/guidelines/delivery.md D11–D13).
//!
//! Each side at most [`MAX_SIDE`] pixels and at most [`MAX_PIXELS`], at
//! most [`MAX_IMAGE_BYTES`], at most [`MAX_IMAGES`] a document. A linked
//! picture, EMF, WMF, SVG, TIFF or GIF, or one over a cap, keeps its place
//! and its alt text without a picture. A chart or SmartArt is omitted; an
//! OLE object too; a text box or shape is not drawn.

use zeroize::Zeroizing;

use super::body::Walker;
use super::runs::Content;
use super::xml::{Ns, Tag, Xml};
use super::zip::{Count, Zip};
use super::{Borrowed, Budget, DocxError, WALL_CLOCK, read};
use crate::document::pages::fed::Fed;
use crate::document::pdf::RandomRead;
use crate::outcome::Omitted;
use crate::text::clean_label;

/// A side of a picture is at most this many pixels.
pub const MAX_SIDE: u32 = 8192;
/// A picture has at most this many pixels.
pub const MAX_PIXELS: u64 = 24_000_000;
/// A picture's part is at most this many bytes.
pub const MAX_IMAGE_BYTES: usize = 8 << 20;
/// A document shows at most this many pictures.
pub const MAX_IMAGES: usize = 64;
/// Alt text is at most this many bytes.
pub const MAX_ALT_BYTES: usize = 1024;
/// How much of a picture is read to check its header while parsing.
const HEADER_BYTES: usize = 256 << 10;
const EMU_PER_PIXEL: u64 = 9525;

/// A picture as served: its verified bytes and sniffed type.
pub struct DocxImage {
    pub bytes: Zeroizing<Vec<u8>>,
    pub media_type: &'static str,
}

/// What a drawing's subtree names.
#[derive(Default)]
struct Found {
    extent: Option<(u64, u64)>,
    alt: Option<String>,
    uri: Option<String>,
    embed: Option<String>,
    linked: bool,
    ole: bool,
}

fn scan(xml: &mut Xml<'_>, tag: &Tag, found: &mut Found) -> Result<(), DocxError> {
    xml.children(tag, |xml, child| {
        match (child.ns, child.local.as_str()) {
            (Ns::Wp, "extent") => {
                let side = |name| child.plain(name).and_then(|v| v.parse::<u64>().ok());
                found.extent = found.extent.or(side("cx").zip(side("cy")));
            }
            (Ns::Wp, "docPr") => {
                let alt = child.plain("descr").or(child.plain("title"));
                found.alt = found.alt.take().or(alt.map(str::to_owned));
            }
            (Ns::A, "graphicData") => {
                found.uri = found.uri.take().or(child.plain("uri").map(str::to_owned));
            }
            (Ns::A, "blip") => {
                found.embed = found
                    .embed
                    .take()
                    .or(child.attr(Ns::R, "embed").map(str::to_owned));
                found.linked |= child.attr(Ns::R, "link").is_some();
            }
            (Ns::V, "imagedata") => {
                found.embed = found
                    .embed
                    .take()
                    .or(child.attr(Ns::R, "id").map(str::to_owned));
            }
            (Ns::V, "shape") => {
                found.alt = found.alt.take().or(child.plain("alt").map(str::to_owned));
            }
            (Ns::O, "OLEObject") => found.ole = true,
            (Ns::V, "textbox") | (Ns::W, "txbxContent") => return xml.skip(&child),
            _ => {}
        }
        scan(xml, &child, found)
    })
}

/// A DrawingML `w:drawing`.
pub(super) fn drawing(
    walker: &mut Walker<'_, '_>,
    xml: &mut Xml<'_>,
    tag: &Tag,
    out: &mut Content,
) -> Result<(), DocxError> {
    let mut found = Found::default();
    scan(xml, tag, &mut found)?;
    let uri = found.uri.as_deref().unwrap_or_default();
    if uri.ends_with("/chart") || uri.ends_with("/diagram") {
        walker.flags.omitted = true;
        out.after.push(Fed::Omitted(Omitted::Chart));
        return Ok(());
    }
    if found.embed.is_some() || found.linked {
        place(walker, found, out)?;
    }
    Ok(())
}

/// A VML `w:pict`: a picture, an OLE object's preview, or a shape.
pub(super) fn pict(
    walker: &mut Walker<'_, '_>,
    xml: &mut Xml<'_>,
    tag: &Tag,
    out: &mut Content,
) -> Result<(), DocxError> {
    let mut found = Found::default();
    scan(xml, tag, &mut found)?;
    if found.ole {
        walker.flags.omitted = true;
        out.after.push(Fed::Omitted(Omitted::Object));
    } else if found.embed.is_some() {
        place(walker, found, out)?;
    }
    Ok(())
}

fn place(walker: &mut Walker<'_, '_>, found: Found, out: &mut Content) -> Result<(), DocxError> {
    // A picture in a table cell is left out unread: it takes no slot.
    let shown = match found.embed.as_deref() {
        Some(id) if !walker.in_cell => checked(walker, id)?,
        _ => None,
    };
    let from_extent = |emu: u64| {
        u32::try_from(emu / EMU_PER_PIXEL)
            .ok()
            .filter(|px| (1..=MAX_SIDE).contains(px))
    };
    let (width, height) = match found.extent {
        Some((cx, cy)) if from_extent(cx).is_some() && from_extent(cy).is_some() => {
            (from_extent(cx), from_extent(cy))
        }
        _ => shown.map_or((None, None), |(_, w, h)| (Some(w), Some(h))),
    };
    let alt = found
        .alt
        .and_then(|alt| clean_label(&alt, MAX_ALT_BYTES))
        .map(|alt| fit(alt, MAX_ALT_BYTES));
    out.after.push(Fed::Image {
        image: shown.map(|(index, ..)| index),
        width,
        height,
        alt,
    });
    Ok(())
}

fn fit(mut text: String, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

/// The picture a relationship names, when it is shown: its index in the
/// document's table and its size in pixels.
fn checked(walker: &mut Walker<'_, '_>, id: &str) -> Result<Option<(u32, u32, u32)>, DocxError> {
    if !walker.related || walker.images.len() >= MAX_IMAGES {
        return Ok(None);
    }
    let Some(name) = walker.package.image(id).map(str::to_owned) else {
        return Ok(None);
    };
    let head = match walker.zip.prefix(&name, MAX_IMAGE_BYTES, HEADER_BYTES) {
        Ok(Some(head)) => head,
        Ok(None) | Err(DocxError::TooLarge) => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some((_, width, height)) = header(&head) else {
        return Ok(None);
    };
    let index = walker.images.len() as u32;
    walker.images.push(name);
    Ok(Some((index, width, height)))
}

/// A PNG's or JPEG's type and size, from its own complete header, within
/// the caps: a PNG's whole IHDR chunk with its CRC, a JPEG's whole
/// start-of-frame segment.
pub(super) fn header(bytes: &[u8]) -> Option<(&'static str, u32, u32)> {
    let (kind, width, height) = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let (width, height) = png_size(bytes)?;
        ("image/png", width, height)
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        let (width, height) = jpeg_size(bytes)?;
        ("image/jpeg", width, height)
    } else {
        return None;
    };
    let fits = (1..=MAX_SIDE).contains(&width)
        && (1..=MAX_SIDE).contains(&height)
        && u64::from(width) * u64::from(height) <= MAX_PIXELS;
    fits.then_some((kind, width, height))
}

/// The first chunk: 13 bytes of IHDR, its CRC over type and data.
fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let word = |at: usize| Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    if word(8)? != 13 || bytes.get(12..16)? != b"IHDR" {
        return None;
    }
    if rawzip::crc32(bytes.get(12..29)?) != word(29)? {
        return None;
    }
    Some((word(16)?, word(20)?))
}

/// A JPEG's frame size from its first start-of-frame segment; segments
/// follow one another with no gap, and the frame's length must hold its
/// components exactly.
fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2;
    loop {
        if *bytes.get(at)? != 0xFF {
            return None;
        }
        while *bytes.get(at)? == 0xFF {
            at += 1;
        }
        let marker = *bytes.get(at)?;
        at += 1;
        if matches!(marker, 0x01 | 0xD0..=0xD7) {
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        let length = usize::from(u16::from_be_bytes([*bytes.get(at)?, *bytes.get(at + 1)?]));
        if length < 2 {
            return None;
        }
        let segment = bytes.get(at..at + length)?;
        if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let components = usize::from(*segment.get(7)?);
            if length != 8 + 3 * components || !(1..=4).contains(&components) {
                return None;
            }
            let height = u16::from_be_bytes([segment[3], segment[4]]);
            let width = u16::from_be_bytes([segment[5], segment[6]]);
            return Some((u32::from(width), u32::from(height)));
        }
        at += length;
    }
}

/// Picture `index` of the document in `src`: the document is read again,
/// and the picture's part read whole, its CRC and header checked; `None`
/// when there is no such picture.
pub fn image<R: RandomRead + ?Sized>(src: &R, index: u32) -> Result<Option<DocxImage>, DocxError> {
    let src = Borrowed(src);
    let budget = Budget::new(WALL_CLOCK);
    let docx = read(&src, &budget)?;
    let Some(name) = docx.images.get(index as usize) else {
        return Ok(None);
    };
    let mut zip = Zip::open(&src, &budget)?;
    let Some(bytes) = zip.part(name, MAX_IMAGE_BYTES, Count::Binary)? else {
        return Ok(None);
    };
    budget.check()?;
    Ok(header(&bytes).map(|(media_type, ..)| DocxImage { bytes, media_type }))
}
