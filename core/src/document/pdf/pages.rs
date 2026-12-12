//! A PDF's pages, counted as the leaves of its page tree whatever its
//! `/Count` claims, and the web addresses of one page's link annotations
//! (docs/guidelines/envelopes.md E10; docs/guidelines/text.md T4, T6).
//!
//! Only a Link annotation whose action is `/URI` yields an address: every
//! other action (`Launch`, `GoToR`, `JavaScript`, a destination) yields
//! nothing, and the address is the raw string, checked by the caller as a
//! web address before anyone may open it. Each address carries the
//! annotation it came from (its place in `/Annots` and its checked
//! reference), so a hotspot binds to that annotation and no other; a
//! direct annotation, which has no such identity, yields nothing.

use std::collections::HashSet;

use super::lexer::{Dict, MAX_ITEMS, Obj};
use super::reader::Doc;
use super::{
    Borrowed, Limits, MAX_DEPTH, MAX_LINK_BYTES, MAX_LINKS_PER_PAGE, MAX_PDF_PAGES, PdfError,
    RandomRead,
};

/// A page's annotations are read up to this many.
const MAX_ANNOTATIONS: usize = 2000;

/// One `/URI` Link annotation of a page, held by reference: a direct
/// annotation has no identity PDF.js and core can both check, so it is
/// never listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PdfLink {
    /// Its place in the page's `/Annots` array, from 0.
    pub annotation: u32,
    /// Its object number and generation, checked against the
    /// cross-reference and the object's own head.
    pub reference: (u32, u32),
    /// The raw address, one character per byte as PDF.js takes it.
    pub uri: String,
}

impl PdfLink {
    /// The id PDF.js gives the annotation: `12R`, or `12R3` for
    /// generation 3.
    pub fn renderer_id(&self) -> String {
        match self.reference {
            (number, 0) => format!("{number}R"),
            (number, generation) => format!("{number}R{generation}"),
        }
    }
}

/// The page count of a PDF: what intake and task 28's host file call.
pub fn page_count<R: RandomRead + ?Sized>(src: &R) -> Result<u32, PdfError> {
    super::inspect(src).map(|facts| facts.pages)
}

/// Page `page`'s `/URI` Link annotations, in order, at most 200 and each
/// address at most 2,048 bytes; none for a protected file or a page past
/// the end.
pub fn page_links<R: RandomRead + ?Sized>(src: &R, page: u32) -> Result<Vec<PdfLink>, PdfError> {
    page_links_with(src, page, Limits::default())
}

pub(crate) fn page_links_with<R: RandomRead + ?Sized>(
    src: &R,
    page: u32,
    limits: Limits,
) -> Result<Vec<PdfLink>, PdfError> {
    let src = Borrowed(src);
    let mut doc = Doc::new(&src, limits)?;
    let read = read_links(&mut doc, page);
    // Encryption seen anywhere, even by a read that then failed: no links.
    if doc.protected() {
        return Ok(Vec::new());
    }
    read
}

fn read_links(doc: &mut Doc<'_>, page: u32) -> Result<Vec<PdfLink>, PdfError> {
    doc.index()?;
    if doc.protected() {
        return Ok(Vec::new());
    }
    let found = doc.retrying(|doc| match walk(doc, Some(page))?.1 {
        Some(leaf) => links(doc, &leaf),
        None => Ok(Vec::new()),
    })?;
    doc.budget.check()?;
    Ok(found)
}

pub(super) fn count(doc: &mut Doc<'_>) -> Result<u32, PdfError> {
    match walk(doc, None)?.0 {
        0 => Err(PdfError::Malformed),
        pages => Ok(pages),
    }
}

/// Walks the page tree depth first: each node at most once, at most
/// [`MAX_DEPTH`] deep. Answers the leaves counted and, when `want` is
/// given, that leaf.
fn walk(doc: &mut Doc<'_>, want: Option<u32>) -> Result<(u32, Option<Dict>), PdfError> {
    let root = doc
        .trailer
        .get(b"Root")
        .cloned()
        .ok_or(PdfError::Malformed)?;
    let root = doc.dict(root)?;
    let tree = root.get(b"Pages").cloned().ok_or(PdfError::Malformed)?;
    let mut seen = HashSet::new();
    let mut stack = vec![(tree, 0usize)];
    let mut leaves = 0u32;
    while let Some((node, depth)) = stack.pop() {
        doc.budget.spend(8)?;
        if depth > MAX_DEPTH {
            return Err(PdfError::Malformed);
        }
        if let Obj::Ref(number, _) = node
            && !seen.insert(number)
        {
            return Err(PdfError::Malformed);
        }
        let dict = doc.dict(node)?;
        let leaf = dict.name(b"Type") == Some(b"Page") || dict.get(b"Kids").is_none();
        if leaf {
            if dict.name(b"Type") == Some(b"Pages") {
                return Err(PdfError::Malformed);
            }
            if want == Some(leaves) {
                return Ok((leaves + 1, Some(dict)));
            }
            leaves += 1;
            if leaves > MAX_PDF_PAGES {
                return Err(PdfError::TooLarge);
            }
            continue;
        }
        let kids = dict.get(b"Kids").cloned().ok_or(PdfError::Malformed)?;
        let Obj::Array(kids) = doc.resolve(kids)? else {
            return Err(PdfError::Malformed);
        };
        if stack.len() + kids.len() > 2 * MAX_ITEMS {
            return Err(PdfError::TooLarge);
        }
        stack.extend(kids.into_iter().rev().map(|kid| (kid, depth + 1)));
    }
    Ok((leaves, None))
}

fn links(doc: &mut Doc<'_>, page: &Dict) -> Result<Vec<PdfLink>, PdfError> {
    let Some(annotations) = page.get(b"Annots").cloned() else {
        return Ok(Vec::new());
    };
    let Obj::Array(annotations) = doc.resolve(annotations)? else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for (index, annotation) in annotations.into_iter().take(MAX_ANNOTATIONS).enumerate() {
        if found.len() == MAX_LINKS_PER_PAGE {
            break;
        }
        // Only an annotation held by reference, under the generation the
        // file gives it, can be named to PDF.js.
        let Obj::Ref(number, generation) = annotation else {
            continue;
        };
        if !doc.generation_holds(number, generation)? {
            continue;
        }
        if let Some(uri) = uri(doc, annotation)? {
            found.push(PdfLink {
                annotation: u32::try_from(index).map_err(|_| PdfError::TooLarge)?,
                reference: (number, generation),
                uri,
            });
        }
    }
    Ok(found)
}

/// A Link annotation's `/URI` action, the address as bytes taken one per
/// character as PDF.js takes them; anything else is none. A link or action
/// dictionary that repeats a key with another value, which PDF.js would
/// read by its last, is malformed.
fn uri(doc: &mut Doc<'_>, annotation: Obj) -> Result<Option<String>, PdfError> {
    let Obj::Dict(annotation) = doc.resolve(annotation)? else {
        return Ok(None);
    };
    if !annotation
        .all(b"Subtype")
        .any(|subtype| subtype.name() == Some(b"Link"))
    {
        return Ok(None);
    }
    if annotation.conflicts() {
        return Err(PdfError::Malformed);
    }
    let Some(action) = annotation.get(b"A").cloned() else {
        return Ok(None);
    };
    let Obj::Dict(action) = doc.resolve(action)? else {
        return Ok(None);
    };
    if action.conflicts() {
        return Err(PdfError::Malformed);
    }
    if action.name(b"S") != Some(b"URI") {
        return Ok(None);
    }
    let Some(address) = action.get(b"URI").cloned() else {
        return Ok(None);
    };
    Ok(match doc.resolve(address)? {
        Obj::Str(bytes) if !bytes.is_empty() && bytes.len() <= MAX_LINK_BYTES => {
            Some(bytes.iter().map(|byte| char::from(*byte)).collect())
        }
        _ => None,
    })
}
