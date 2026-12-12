//! A content stream's text operators: the text state, line and word
//! breaks, `TJ` gaps, form XObjects and inline images skipped
//! (docs/guidelines/agents.md A12; docs/guidelines/text.md T2, T6;
//! docs/guidelines/envelopes.md E10).
//!
//! A page stops, marked, at the first cap it reaches: its operators, its
//! text, a `TJ` array's items, the depth of its saved graphics states, an
//! inline image whose end is unknown, or a malformed token. A content or
//! form stream that cannot be read marks the page damaged.

use std::collections::HashSet;
use std::rc::Rc;

use unicode_segmentation::GraphemeCursor;

use super::super::PdfError;
use super::super::fonts::{self, Font};
use super::super::lexer::{Dict, MAX_ITEMS, Obj, Token};
use super::super::reader::Doc;
use super::super::xref::soft;
use super::font_cache::Fonts;
use super::image::skip_image;
use super::operand::{next, number, operand};
use super::{MAX_FORM_DEPTH, MAX_PAGE_OPERATORS, MAX_PAGE_TEXT};

/// Graphics states nest at most this deep; a deeper `q` stops the page,
/// so a `Q` never restores a state other than the one its `q` saved.
const MAX_SAVED: usize = 64;
/// A `TJ` adjustment at least this far forward, in thousandths of an em,
/// reads as a space.
const GAP: f64 = 200.0;
/// Operands kept before an operator; more are dropped from the front.
const MAX_OPERANDS: usize = 64;

/// What a page or form draws with: its fonts and XObjects, resolved once
/// and shared by every page and form that inherits them.
#[derive(Default)]
pub(super) struct Resources {
    fonts: Dict,
    forms: Dict,
}

impl Resources {
    pub(super) fn read(doc: &mut Doc<'_>, value: Obj) -> Result<Self, PdfError> {
        let Some(Obj::Dict(mut dict)) = soft(doc.resolve(value))? else {
            return Ok(Self::default());
        };
        Ok(Self {
            fonts: resolved(doc, take(&mut dict, b"Font"))?,
            forms: resolved(doc, take(&mut dict, b"XObject"))?,
        })
    }
}

/// The value `key` has, moved out of `dict`.
pub(super) fn take(dict: &mut Dict, key: &[u8]) -> Option<Obj> {
    dict.0
        .iter_mut()
        .find(|(name, _)| name.as_slice() == key)
        .map(|(_, value)| std::mem::replace(value, Obj::Null))
}

#[derive(Default)]
pub(super) struct Page {
    pub(super) text: String,
    pub(super) invisible: bool,
    operators: u64,
    /// A cap was reached: the rest of the page is not read.
    pub(super) full: bool,
    /// Text was cut from an operand, or a form past the depth cap was not
    /// read; the page read on.
    pub(super) clipped: bool,
    /// A malformed token stopped the page, or a content or form stream
    /// could not be read.
    pub(super) damaged: bool,
    /// Form XObjects already run on this page.
    forms: HashSet<u32>,
    /// Shared by the page's forms, so their lines come apart too.
    cursor: Cursor,
}

/// The text state carried by the graphics state.
#[derive(Clone)]
struct State {
    font: Rc<Font>,
    mode: i64,
}

/// Where text was last shown, so lines and words come apart.
#[derive(Default)]
struct Cursor {
    y: f64,
    shown: Option<f64>,
    moved: bool,
    broke: bool,
}

pub(super) fn read_page(
    doc: &mut Doc<'_>,
    page: &Dict,
    resources: Rc<Resources>,
    out: &mut Page,
    fonts: &mut Fonts,
) -> Result<(), PdfError> {
    let Some(contents) = page.get(b"Contents") else {
        return Ok(());
    };
    let parts = match contents {
        Obj::Ref(..) => match soft(doc.resolve(contents.clone()))? {
            Some(Obj::Array(parts)) => parts,
            _ => vec![contents.clone()],
        },
        Obj::Array(parts) => parts.clone(),
        Obj::Null => return Ok(()),
        _ => {
            out.damaged = true;
            return Ok(());
        }
    };
    // Streams are one content stream joined: a token may cross them. One
    // that cannot be read ends the page there, marked: what it would have
    // set, such as invisible text, is unknown to everything after it.
    let mut data = Vec::new();
    for part in parts.iter().take(MAX_ITEMS) {
        let Some(Some((_, bytes))) = soft(fonts::stream(doc, part))? else {
            out.damaged = true;
            break;
        };
        data.extend_from_slice(&bytes);
        data.push(b'\n');
    }
    let state = State {
        font: Rc::new(Font::standard()),
        mode: 0,
    };
    run(doc, &data, &resources, state, out, fonts, 0)
}

fn resolved(doc: &mut Doc<'_>, value: Option<Obj>) -> Result<Dict, PdfError> {
    Ok(match value {
        Some(value) => match soft(doc.resolve(value))? {
            Some(Obj::Dict(dict)) => dict,
            _ => Dict::default(),
        },
        None => Dict::default(),
    })
}

/// One content stream's operators with `resources`, its font names its
/// own while it runs.
fn run(
    doc: &mut Doc<'_>,
    data: &[u8],
    resources: &Rc<Resources>,
    state: State,
    page: &mut Page,
    fonts: &mut Fonts,
    depth: usize,
) -> Result<(), PdfError> {
    fonts.enter();
    let ran = operators(doc, data, resources, state, page, fonts, depth);
    fonts.leave();
    ran
}

fn operators(
    doc: &mut Doc<'_>,
    data: &[u8],
    resources: &Rc<Resources>,
    mut state: State,
    page: &mut Page,
    fonts: &mut Fonts,
    depth: usize,
) -> Result<(), PdfError> {
    let mut saved: Vec<State> = Vec::new();
    let mut operands: Vec<Obj> = Vec::new();
    let mut at = 0u64;
    loop {
        if page.full {
            return Ok(());
        }
        let token = match next(&doc.budget, data, &mut at) {
            Ok(Some(token)) => token,
            Ok(None) => return Ok(()),
            Err(PdfError::Malformed) => return page.damage(),
            Err(error) => return Err(error),
        };
        let Token::Word(operator) = token else {
            // Only the last operand is ever read as text, so an earlier
            // string or array is let go.
            if let Some(last @ (Obj::Str(_) | Obj::Array(_))) = operands.last_mut() {
                *last = Obj::Null;
            }
            if operands.len() == MAX_OPERANDS {
                operands.remove(0);
            }
            match operand(&doc.budget, data, &mut at, token, &mut page.clipped) {
                Ok(Some(value)) => operands.push(value),
                Ok(None) => return page.stop(),
                Err(PdfError::Malformed) => return page.damage(),
                Err(error) => return Err(error),
            }
            continue;
        };
        page.operators += 1;
        if page.operators > MAX_PAGE_OPERATORS {
            return page.stop();
        }
        match operator.as_slice() {
            b"q" if saved.len() == MAX_SAVED => return page.stop(),
            b"q" => saved.push(state.clone()),
            b"Q" => {
                if let Some(restored) = saved.pop() {
                    state = restored;
                }
            }
            b"BT" => {
                page.cursor.y = 0.0;
                page.cursor.moved = true;
            }
            b"Td" | b"TD" => {
                if let Some(ty) = operands.get(1).and_then(number) {
                    page.cursor.y += ty;
                }
                page.cursor.moved = true;
            }
            b"Tm" => {
                if let Some(y) = operands.get(5).and_then(number) {
                    page.cursor.y = y;
                }
                page.cursor.moved = true;
            }
            b"T*" => page.cursor.broke = true,
            b"Tr" => state.mode = operands.first().and_then(Obj::int).unwrap_or(0),
            b"Tf" => {
                if let Some(name) = operands.first().and_then(Obj::name) {
                    state.font = fonts.get(doc, &resources.fonts, name)?;
                }
            }
            b"Tj" | b"'" | b"\"" => {
                if operator != b"Tj" {
                    page.cursor.broke = true;
                }
                if let Some(last @ Obj::Str(_)) = operands.last() {
                    show(doc, &state, page, std::slice::from_ref(last))?;
                }
            }
            b"TJ" => {
                if let Some(Obj::Array(items)) = operands.last() {
                    show(doc, &state, page, items)?;
                }
            }
            b"Do" => {
                if let Some(name) = operands.first().and_then(Obj::name)
                    && let Some(form) = resources.forms.get(name)
                {
                    form_text(doc, form, resources, &state, page, fonts, depth)?;
                }
            }
            b"BI" => match skip_image(doc, data, &mut at) {
                Ok(true) => {}
                Ok(false) => return page.stop(),
                Err(PdfError::Malformed) => return page.damage(),
                Err(error) => return Err(error),
            },
            _ => {}
        }
        operands.clear();
    }
}

impl Page {
    /// A cap was reached: the page stops here, marked.
    fn stop(&mut self) -> Result<(), PdfError> {
        self.full = true;
        Ok(())
    }

    /// A malformed token: the page stops here, marked damaged.
    fn damage(&mut self) -> Result<(), PdfError> {
        self.damaged = true;
        self.stop()
    }
}

/// Shows strings and `TJ` gaps in the current font, after a line break or
/// a space when the text moved since it was last shown.
fn show(doc: &Doc<'_>, state: &State, page: &mut Page, items: &[Obj]) -> Result<(), PdfError> {
    let (text, cursor) = (&mut page.text, &mut page.cursor);
    let line = cursor.broke || cursor.shown.is_some_and(|y| (y - cursor.y).abs() > 0.01);
    if !text.is_empty() && line {
        if !text.ends_with('\n') {
            text.push('\n');
        }
    } else if cursor.moved && !text.is_empty() && !text.ends_with(char::is_whitespace) {
        text.push(' ');
    }
    cursor.broke = false;
    cursor.moved = false;
    cursor.shown = Some(cursor.y);
    let start = text.len();
    for item in items {
        if text.len() > MAX_PAGE_TEXT {
            break;
        }
        doc.budget.spend(1)?;
        match item {
            Obj::Str(bytes) => state.font.decode(&doc.budget, bytes, text, MAX_PAGE_TEXT)?,
            other => {
                if number(other).is_some_and(|gap| gap <= -GAP)
                    && !text.is_empty()
                    && !text.ends_with(char::is_whitespace)
                {
                    text.push(' ');
                }
            }
        }
    }
    if matches!(state.mode, 3 | 7) && !text[start..].trim().is_empty() {
        page.invisible = true;
    }
    if text.len() > MAX_PAGE_TEXT {
        let end = cluster_floor(text, MAX_PAGE_TEXT);
        text.truncate(end);
        page.full = true;
    }
    Ok(())
}

/// The last extended grapheme boundary at or before `limit` (T2), so a
/// cut never splits a character a person sees as one.
fn cluster_floor(text: &str, limit: usize) -> usize {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut cursor = GraphemeCursor::new(end, text.len(), true);
    if matches!(cursor.is_boundary(text, 0), Ok(true)) {
        return end;
    }
    cursor.prev_boundary(text, 0).ok().flatten().unwrap_or(0)
}

/// A form XObject's own content with its own resources, or the caller's;
/// an image or anything else is never decoded. A form not yet run on the
/// page that would nest past [`MAX_FORM_DEPTH`] is left unread, marked.
fn form_text(
    doc: &mut Doc<'_>,
    form: &Obj,
    resources: &Rc<Resources>,
    state: &State,
    page: &mut Page,
    fonts: &mut Fonts,
    depth: usize,
) -> Result<(), PdfError> {
    let Obj::Ref(number, _) = *form else {
        return Ok(());
    };
    // Seen once per page: a form or image run or passed over already, or
    // one that cannot be read; a form left unread at the cap is not seen.
    if page.forms.contains(&number) {
        return Ok(());
    }
    let Some(mut dict) = soft(fonts::stream_dict(doc, form))?.flatten() else {
        page.forms.insert(number);
        page.damaged = true;
        return Ok(());
    };
    if dict.name(b"Subtype") == Some(b"Form") && depth >= MAX_FORM_DEPTH {
        page.clipped = true;
        return Ok(());
    }
    page.forms.insert(number);
    if dict.name(b"Subtype") != Some(b"Form") {
        return Ok(());
    }
    let Some(Some((_, data))) = soft(fonts::stream(doc, form))? else {
        page.damaged = true;
        return Ok(());
    };
    let own = match take(&mut dict, b"Resources") {
        Some(value) => Rc::new(Resources::read(doc, value)?),
        None => Rc::clone(resources),
    };
    run(doc, &data, &own, state.clone(), page, fonts, depth + 1)
}
