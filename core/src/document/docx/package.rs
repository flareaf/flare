//! A DOCX package's map: its content types, the one officeDocument
//! relationship that names the main part, and the main part's own
//! relationships (docs/guidelines/text.md T7; docs/guidelines/envelopes.md
//! E1–E3; docs/guidelines/delivery.md D11–D13).
//!
//! Parts are found only through `[Content_Types].xml` and `_rels/.rels`,
//! never by guessing `word/document.xml`; exactly one internal
//! officeDocument relationship, typed as WordprocessingML, names the main
//! part, and a relationship id appears once. A relationship is matched by
//! its whole type URI, transitional or Strict; any other type is never
//! followed. A part is read only when its content type is the one its
//! relationship expects and its name is no macro project, embedding,
//! ActiveX control, custom XML or binary part. An external target is kept
//! only for a hyperlink, and only when it is a whole T4 web address of at
//! most 2048 bytes as written; it is never fetched.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::xml::{Ns, Xml};
use super::zip::{Count, Zip};
use super::{Budget, DocxError};
use crate::text::links::web_address;

/// Content types, relationships and other small parts: at most 4 MiB each.
pub const MAX_SMALL_PART: usize = 4 << 20;
/// A relationships part has at most this many relationships.
const MAX_RELATIONSHIPS: usize = 8192;
/// A hyperlink's target is at most this many bytes.
pub const MAX_LINK_BYTES: usize = 2048;

const TRANSITIONAL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/";
const STRICT: &str = "http://purl.oclc.org/ooxml/officeDocument/relationships/";
const VBA_PROJECT: &str = "http://schemas.microsoft.com/office/2006/relationships/vbaProject";
const WORD: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.";

const MAIN_TYPES: [&str; 4] = [
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.template.main+xml",
    "application/vnd.ms-word.document.macroenabled.main+xml",
    "application/vnd.ms-word.template.macroenabledtemplate.main+xml",
];

/// The relationship types the reader knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PartKind {
    Main,
    Styles,
    Numbering,
    Footnotes,
    Endnotes,
    Image,
    /// Noticed, never read.
    Comments,
    /// Noticed, never read.
    VbaProject,
}

impl PartKind {
    /// Whether a part of this kind may be read as `content_type`.
    fn reads(self, content_type: &str) -> bool {
        let word = |part: &str| content_type.strip_prefix(WORD) == Some(part);
        match self {
            Self::Main => MAIN_TYPES.contains(&content_type),
            Self::Styles => word("styles+xml"),
            Self::Numbering => word("numbering+xml"),
            Self::Footnotes => word("footnotes+xml"),
            Self::Endnotes => word("endnotes+xml"),
            Self::Image => matches!(content_type, "image/png" | "image/jpeg" | "image/jpg"),
            Self::Comments | Self::VbaProject => false,
        }
    }
}

/// A relationship type the reader follows, by its whole URI.
enum Typed {
    Part(PartKind),
    Hyperlink,
}

fn typed(uri: &str) -> Option<Typed> {
    if uri == VBA_PROJECT {
        return Some(Typed::Part(PartKind::VbaProject));
    }
    let name = uri
        .strip_prefix(TRANSITIONAL)
        .or_else(|| uri.strip_prefix(STRICT))?;
    Some(match name {
        "officeDocument" => Typed::Part(PartKind::Main),
        "styles" => Typed::Part(PartKind::Styles),
        "numbering" => Typed::Part(PartKind::Numbering),
        "footnotes" => Typed::Part(PartKind::Footnotes),
        "endnotes" => Typed::Part(PartKind::Endnotes),
        "image" => Typed::Part(PartKind::Image),
        "comments" => Typed::Part(PartKind::Comments),
        "hyperlink" => Typed::Hyperlink,
        _ => return None,
    })
}

/// One relationship of a part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Rel {
    /// A part of this package, by name.
    Part { name: String, kind: PartKind },
    /// An external hyperlink's checked target, never fetched.
    Link(Rc<str>),
}

/// The package as the reader uses it.
pub(super) struct Package {
    /// The main part's name.
    pub main: String,
    /// The main part's relationships by id.
    rels: HashMap<String, Rel>,
    /// Content types by extension and by part name, lower case.
    types: Types,
    /// A macro project is present (never read).
    pub macros: bool,
}

type Types = (HashMap<String, String>, HashMap<String, String>);

/// A part never read, whatever relationship names it.
fn blocked(name: &str) -> bool {
    let name = name.to_lowercase();
    name.ends_with(".bin")
        || name.contains("vbaproject")
        || name.contains("embeddings/")
        || name.contains("activex")
        || name.starts_with("customxml/")
}

impl Package {
    pub fn read(zip: &mut Zip<'_>, budget: &Budget) -> Result<Self, DocxError> {
        let content = zip
            .part("[Content_Types].xml", MAX_SMALL_PART, Count::Text)?
            .ok_or(DocxError::Malformed)?;
        let types = content_types(&content, budget)?;
        drop(content);
        let root = rels_at(zip, budget, "_rels/.rels", "")?;
        let mut mains = root.values().filter_map(|rel| match rel {
            Rel::Part {
                name,
                kind: PartKind::Main,
            } => Some(name.clone()),
            _ => None,
        });
        let (Some(main), None) = (mains.next(), mains.next()) else {
            return Err(DocxError::Malformed);
        };
        let main_type = type_of(&types, &main).unwrap_or_default().to_owned();
        if !PartKind::Main.reads(&main_type) || blocked(&main) {
            return Err(DocxError::Malformed);
        }
        let (folder, file) = main.rsplit_once('/').unwrap_or(("", main.as_str()));
        let rels = rels_at(zip, budget, &format!("{folder}/_rels/{file}.rels"), folder)?;
        let macros = main_type.contains("macroenabled")
            || zip
                .names()
                .any(|name| name.to_lowercase().ends_with("vbaproject.bin"))
            || rels
                .values()
                .any(|rel| matches!(rel, Rel::Part { kind, .. } if *kind == PartKind::VbaProject));
        Ok(Self {
            main,
            rels,
            types,
            macros,
        })
    }

    /// The part a relationship of `kind` names, the first by id, when it may
    /// be read.
    pub fn part_of(&self, kind: PartKind) -> Option<&str> {
        let mut found: Vec<(&String, &str)> = self
            .rels
            .iter()
            .filter_map(|(id, rel)| match rel {
                Rel::Part { name, kind: k } if *k == kind => Some((id, name.as_str())),
                _ => None,
            })
            .collect();
        found.sort();
        found
            .first()
            .map(|(_, name)| *name)
            .filter(|name| self.readable(name, kind))
    }

    /// Whether the main part has a relationship of `kind`, read or not.
    pub fn has(&self, kind: PartKind) -> bool {
        self.rels
            .values()
            .any(|rel| matches!(rel, Rel::Part { kind: k, .. } if *k == kind))
    }

    /// The picture relationship `id` names, when it may be read.
    pub fn image(&self, id: &str) -> Option<&str> {
        match self.rels.get(id)? {
            Rel::Part {
                name,
                kind: PartKind::Image,
            } if self.readable(name, PartKind::Image) => Some(name),
            _ => None,
        }
    }

    /// The checked target of hyperlink `id`.
    pub fn link(&self, id: &str) -> Option<Rc<str>> {
        match self.rels.get(id)? {
            Rel::Link(target) => Some(Rc::clone(target)),
            Rel::Part { .. } => None,
        }
    }

    fn readable(&self, name: &str, kind: PartKind) -> bool {
        !blocked(name) && type_of(&self.types, name).is_some_and(|ty| kind.reads(ty))
    }
}

/// A part's content type: its override, else its extension's default.
fn type_of<'t>(types: &'t Types, name: &str) -> Option<&'t str> {
    let lower = name.to_lowercase();
    types.1.get(&lower).map(String::as_str).or_else(|| {
        let (_, extension) = lower.rsplit_once('.')?;
        types.0.get(extension).map(String::as_str)
    })
}

/// `[Content_Types].xml`: by extension and by part name, all lower case.
fn content_types(part: &[u8], budget: &Budget) -> Result<Types, DocxError> {
    let mut defaults = HashMap::new();
    let mut overrides = HashMap::new();
    let mut xml = Xml::new(part, budget)?;
    let root = xml.root()?;
    if !root.is(Ns::Types, "Types") {
        return Err(DocxError::Malformed);
    }
    xml.children(&root, |xml, tag| {
        let ty = tag.plain("ContentType").map(str::to_lowercase);
        if tag.is(Ns::Types, "Default")
            && let (Some(ext), Some(ty)) = (tag.plain("Extension"), ty.clone())
        {
            defaults.insert(ext.to_lowercase(), ty);
        } else if tag.is(Ns::Types, "Override")
            && let (Some(name), Some(ty)) = (tag.plain("PartName"), ty)
        {
            overrides.insert(name.trim_start_matches('/').to_lowercase(), ty);
        }
        if defaults.len() + overrides.len() > MAX_RELATIONSHIPS {
            return Err(DocxError::TooLarge);
        }
        xml.skip(&tag)
    })?;
    xml.end()?;
    Ok((defaults, overrides))
}

/// A relationships part by id; empty when the package has none. Targets
/// resolve against `folder`, the source part's folder. An id twice is
/// malformed.
fn rels_at(
    zip: &mut Zip<'_>,
    budget: &Budget,
    name: &str,
    folder: &str,
) -> Result<HashMap<String, Rel>, DocxError> {
    let name = name.trim_start_matches('/');
    let Some(part) = zip.part(name, MAX_SMALL_PART, Count::Text)? else {
        return Ok(HashMap::new());
    };
    let mut rels = HashMap::new();
    let mut ids = HashSet::new();
    let mut xml = Xml::new(&part, budget)?;
    let root = xml.root()?;
    if !root.is(Ns::Rels, "Relationships") {
        return Err(DocxError::Malformed);
    }
    xml.children(&root, |xml, tag| {
        if tag.is(Ns::Rels, "Relationship")
            && let (Some(id), Some(ty), Some(target)) =
                (tag.plain("Id"), tag.plain("Type"), tag.plain("Target"))
        {
            if !ids.insert(id.to_owned()) || ids.len() > MAX_RELATIONSHIPS {
                return Err(DocxError::Malformed);
            }
            let external = tag
                .plain("TargetMode")
                .is_some_and(|mode| mode.eq_ignore_ascii_case("External"));
            let rel = match (external, typed(ty)) {
                (true, Some(Typed::Hyperlink)) => Some(target)
                    .filter(|to| to.len() <= MAX_LINK_BYTES && web_address(to).is_some())
                    .map(|to| Rel::Link(Rc::from(to))),
                (false, Some(Typed::Part(kind))) => {
                    resolve(folder, target).map(|name| Rel::Part { name, kind })
                }
                _ => None,
            };
            if let Some(rel) = rel {
                rels.insert(id.to_owned(), rel);
            }
        }
        xml.skip(&tag)
    })?;
    xml.end()?;
    Ok(rels)
}

/// A relationship's internal target as a part name: relative to `folder`
/// unless it starts with `/`; `None` when it climbs out of the package or
/// names a fragment or query.
pub(super) fn resolve(folder: &str, target: &str) -> Option<String> {
    if target.contains(['#', '?', '\\']) || target.contains("://") {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    let base = if target.starts_with('/') { "" } else { folder };
    for segment in base.split('/').chain(target.split('/')) {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            segment => parts.push(segment),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}
