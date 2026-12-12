//! One part's XML, read as a bounded stream of opened elements, text and
//! closes (docs/guidelines/text.md T7; docs/guidelines/envelopes.md E1–E3;
//! docs/guidelines/delivery.md D11–D13).
//!
//! Any `<!DOCTYPE` is malformed, so no entity is ever declared, expanded or
//! fetched; only the five predefined entities and numeric references are
//! read, and any other named reference is malformed, never deleted.
//! Elements nest at most [`MAX_DEPTH`] deep with at most
//! [`MAX_ATTRIBUTES`] attributes each, namespace declarations counted, and
//! at most [`MAX_BINDINGS`] namespace bindings are in scope, refused as
//! they are declared, before a name resolves. One text node is at most
//! [`MAX_TEXT_NODE`] bytes. Text and attribute values come out as decoded,
//! control characters included, so T2 cleans whole words and T4 judges a
//! target as written. A part is read through its end: after the root only
//! whitespace, comments and processing instructions. Names are matched by
//! resolved namespace, the transitional and the Strict spelling alike.

use quick_xml::NsReader;
use quick_xml::XmlVersion;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::ResolveResult;

use super::{Budget, DocxError};

/// Elements nest at most this deep.
pub const MAX_DEPTH: usize = 256;
/// An element carries at most this many attributes.
pub const MAX_ATTRIBUTES: usize = 64;
/// One text node is at most this many bytes.
pub const MAX_TEXT_NODE: usize = 1 << 20;
/// At most this many namespace bindings are in scope at once.
pub const MAX_BINDINGS: usize = 4 * MAX_ATTRIBUTES;

/// A namespace the reader knows, by either of its spellings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ns {
    /// WordprocessingML.
    W,
    /// Office document relationships, as attributes name them.
    R,
    /// DrawingML's word processing drawing.
    Wp,
    /// DrawingML.
    A,
    /// DrawingML pictures.
    Pic,
    /// VML.
    V,
    /// VML's Office extensions.
    O,
    /// Office math.
    M,
    /// Markup compatibility.
    Mc,
    /// Package relationships.
    Rels,
    /// Package content types.
    Types,
    Other,
    None,
}

fn ns_of(uri: &str) -> Ns {
    match uri {
        "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
        | "http://purl.oclc.org/ooxml/wordprocessingml/main" => Ns::W,
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
        | "http://purl.oclc.org/ooxml/officeDocument/relationships" => Ns::R,
        "http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
        | "http://purl.oclc.org/ooxml/drawingml/wordprocessingDrawing" => Ns::Wp,
        "http://schemas.openxmlformats.org/drawingml/2006/main"
        | "http://purl.oclc.org/ooxml/drawingml/main" => Ns::A,
        "http://schemas.openxmlformats.org/drawingml/2006/picture"
        | "http://purl.oclc.org/ooxml/drawingml/picture" => Ns::Pic,
        "urn:schemas-microsoft-com:vml" => Ns::V,
        "urn:schemas-microsoft-com:office:office" => Ns::O,
        "http://schemas.openxmlformats.org/officeDocument/2006/math"
        | "http://purl.oclc.org/ooxml/officeDocument/math" => Ns::M,
        "http://schemas.openxmlformats.org/markup-compatibility/2006" => Ns::Mc,
        "http://schemas.openxmlformats.org/package/2006/relationships" => Ns::Rels,
        "http://schemas.openxmlformats.org/package/2006/content-types" => Ns::Types,
        _ => Ns::Other,
    }
}

fn resolved(result: ResolveResult<'_>) -> Ns {
    match result {
        ResolveResult::Bound(namespace) => ns_of(namespace.0),
        ResolveResult::Unbound => Ns::None,
        ResolveResult::Unknown(_) => Ns::Other,
    }
}

/// One attribute: its namespace, local name and normalized value.
pub(super) struct Attr {
    ns: Ns,
    local: String,
    value: String,
}

/// An opened element; `empty` when it closes itself and no close follows.
pub(super) struct Tag {
    pub ns: Ns,
    pub local: String,
    pub empty: bool,
    attrs: Vec<Attr>,
}

impl Tag {
    pub fn is(&self, ns: Ns, local: &str) -> bool {
        self.ns == ns && self.local == local
    }

    /// The value of the attribute named `local` in `ns`.
    pub fn attr(&self, ns: Ns, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|attr| attr.ns == ns && attr.local == local)
            .map(|attr| attr.value.as_str())
    }

    /// A WordprocessingML attribute.
    pub fn w(&self, local: &str) -> Option<&str> {
        self.attr(Ns::W, local)
    }

    /// An unprefixed attribute, as package parts spell theirs.
    pub fn plain(&self, local: &str) -> Option<&str> {
        self.attr(Ns::None, local)
    }

    /// A WordprocessingML on/off property: absent `w:val`, or anything but
    /// a false spelling, is on.
    pub fn on(&self) -> bool {
        !matches!(self.w("val"), Some("0" | "false" | "off"))
    }
}

/// What the stream holds next.
pub(super) enum Ev {
    Open(Tag),
    Close,
    Text(String),
    End,
}

/// A bounded reader over one part's text.
pub(super) struct Xml<'a> {
    reader: NsReader<&'a [u8]>,
    budget: &'a Budget,
    depth: usize,
    /// Bytes of the text node being read, across its references.
    text: usize,
}

impl<'a> Xml<'a> {
    /// A reader over `part`, which must be UTF-8.
    pub fn new(part: &'a [u8], budget: &'a Budget) -> Result<Self, DocxError> {
        let part = part.strip_prefix(b"\xef\xbb\xbf").unwrap_or(part);
        let text = std::str::from_utf8(part).map_err(|_| DocxError::Malformed)?;
        let mut reader = NsReader::from_str(text);
        let config = reader.config_mut();
        config.trim_text(false);
        config.check_end_names = true;
        config.expand_empty_elements = false;
        reader
            .resolver_mut()
            .set_max_namespace_bindings(MAX_BINDINGS);
        Ok(Self {
            reader,
            budget,
            depth: 0,
            text: 0,
        })
    }

    /// The next opened element, text or close.
    pub fn next(&mut self) -> Result<Ev, DocxError> {
        loop {
            self.budget.step()?;
            let (ns, event) = self
                .reader
                .read_resolved_event()
                .map_err(|_| DocxError::Malformed)?;
            let ns = resolved(ns);
            let text = match event {
                Event::Start(start) => {
                    self.text = 0;
                    self.depth += 1;
                    if self.depth > MAX_DEPTH {
                        return Err(DocxError::Malformed);
                    }
                    return self.tag(ns, &start, false).map(Ev::Open);
                }
                Event::Empty(start) => {
                    self.text = 0;
                    if self.depth >= MAX_DEPTH {
                        return Err(DocxError::Malformed);
                    }
                    return self.tag(ns, &start, true).map(Ev::Open);
                }
                Event::End(_) => {
                    self.text = 0;
                    self.depth = self.depth.checked_sub(1).ok_or(DocxError::Malformed)?;
                    return Ok(Ev::Close);
                }
                Event::Text(text) => text.xml10_content().into_owned(),
                Event::CData(data) => data.xml10_content().into_owned(),
                Event::GeneralRef(reference) => {
                    let named = reference.xml10_content();
                    if reference.is_char_ref() {
                        let c = reference
                            .resolve_char_ref()
                            .map_err(|_| DocxError::Malformed)?;
                        c.map(String::from).unwrap_or_default()
                    } else {
                        // An undeclared entity is malformed, never deleted:
                        // dropping it would join the words around it.
                        resolve_predefined_entity(&named)
                            .map(String::from)
                            .ok_or(DocxError::Malformed)?
                    }
                }
                Event::DocType(_) => return Err(DocxError::Malformed),
                Event::Eof => return Ok(Ev::End),
                Event::Decl(_) | Event::PI(_) | Event::Comment(_) => continue,
            };
            self.text += text.len();
            if self.text > MAX_TEXT_NODE {
                return Err(DocxError::TooLarge);
            }
            if !text.is_empty() {
                return Ok(Ev::Text(text));
            }
        }
    }

    fn tag(&self, ns: Ns, start: &BytesStart<'_>, empty: bool) -> Result<Tag, DocxError> {
        let mut attrs = Vec::new();
        for (count, attr) in start.attributes().enumerate() {
            if count == MAX_ATTRIBUTES {
                return Err(DocxError::Malformed);
            }
            let attr = attr.map_err(|_| DocxError::Malformed)?;
            let key = attr.key.as_ref();
            if key == "xmlns" || key.starts_with("xmlns:") {
                continue;
            }
            let (ns, local) = self.reader.resolver().resolve_attribute(attr.key);
            let value = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|_| DocxError::Malformed)?;
            attrs.push(Attr {
                ns: resolved(ns),
                local: local.as_ref().to_owned(),
                value: value.into_owned(),
            });
        }
        Ok(Tag {
            ns,
            local: start.local_name().as_ref().to_owned(),
            empty,
            attrs,
        })
    }

    /// Passes over the rest of `tag`, which was just opened.
    pub fn skip(&mut self, tag: &Tag) -> Result<(), DocxError> {
        if tag.empty {
            return Ok(());
        }
        let floor = self.depth - 1;
        loop {
            match self.next()? {
                Ev::Close if self.depth == floor => return Ok(()),
                Ev::End => return Err(DocxError::Malformed),
                _ => {}
            }
        }
    }

    /// Calls `each` for every child element of `tag`, which was just
    /// opened, until it closes; text directly inside it is passed over.
    /// `each` must read or skip the child it is given.
    pub fn children(
        &mut self,
        tag: &Tag,
        mut each: impl FnMut(&mut Self, Tag) -> Result<(), DocxError>,
    ) -> Result<(), DocxError> {
        if tag.empty {
            return Ok(());
        }
        loop {
            match self.next()? {
                Ev::Open(child) => each(self, child)?,
                Ev::Text(_) => {}
                Ev::Close => return Ok(()),
                Ev::End => return Err(DocxError::Malformed),
            }
        }
    }

    /// The text directly and deeply inside `tag`, which was just opened.
    pub fn text(&mut self, tag: &Tag) -> Result<String, DocxError> {
        let mut out = String::new();
        if tag.empty {
            return Ok(out);
        }
        let floor = self.depth - 1;
        loop {
            match self.next()? {
                Ev::Text(text) => {
                    if out.len() + text.len() > MAX_TEXT_NODE {
                        return Err(DocxError::TooLarge);
                    }
                    out.push_str(&text);
                }
                Ev::Close if self.depth == floor => return Ok(out),
                Ev::End => return Err(DocxError::Malformed),
                _ => {}
            }
        }
    }

    /// The first element of the part, its root; only whitespace before it.
    pub fn root(&mut self) -> Result<Tag, DocxError> {
        loop {
            match self.next()? {
                Ev::Open(tag) => return Ok(tag),
                Ev::Text(text) if blank(&text) => {}
                Ev::Text(_) | Ev::Close | Ev::End => return Err(DocxError::Malformed),
            }
        }
    }

    /// The rest of the part after its root: whitespace, comments and
    /// processing instructions only, through the end.
    pub fn end(&mut self) -> Result<(), DocxError> {
        loop {
            match self.next()? {
                Ev::End => return Ok(()),
                Ev::Text(text) if blank(&text) => {}
                Ev::Text(_) | Ev::Open(_) | Ev::Close => return Err(DocxError::Malformed),
            }
        }
    }
}

/// XML's own whitespace, the only text outside the root.
fn blank(text: &str) -> bool {
    text.chars().all(|c| matches!(c, ' ' | '\t' | '\r' | '\n'))
}
