//! The fonts a document's content streams have loaded, kept for reuse
//! under one limit: by object number for the whole document, and by
//! resource name for each content stream still running, direct fonts and
//! names of indirect ones alike (docs/guidelines/agents.md A12;
//! docs/guidelines/envelopes.md E10).
//!
//! Past [`KEEP_FONTS`] a font is loaded again where it is named, each load
//! spending fuel through the reader.

use std::collections::HashMap;
use std::rc::Rc;

use super::super::PdfError;
use super::super::fonts::{self, Font};
use super::super::lexer::{Dict, Obj};
use super::super::reader::Doc;

/// At most this many fonts are kept, by number and by name together.
pub(super) const KEEP_FONTS: usize = 256;

#[derive(Default)]
pub(super) struct Fonts {
    by_number: HashMap<u32, Rc<Font>>,
    /// One map per content stream running, innermost last.
    by_name: Vec<HashMap<Vec<u8>, Rc<Font>>>,
    kept: usize,
}

impl Fonts {
    /// A content stream starts: its names are its own.
    pub(super) fn enter(&mut self) {
        self.by_name.push(HashMap::new());
    }

    /// The fonts kept now, by number and by name.
    #[cfg(test)]
    pub(super) fn kept(&self) -> usize {
        let named: usize = self.by_name.iter().map(HashMap::len).sum();
        self.by_number.len() + named
    }

    /// A content stream ends: what its names held is let go.
    pub(super) fn leave(&mut self) {
        if let Some(names) = self.by_name.pop() {
            self.kept -= names.len();
        }
    }

    /// The font `name` is in `fonts_dict`, for the running content stream.
    pub(super) fn get(
        &mut self,
        doc: &mut Doc<'_>,
        fonts_dict: &Dict,
        name: &[u8],
    ) -> Result<Rc<Font>, PdfError> {
        if let Some(font) = self.by_name.last().and_then(|names| names.get(name)) {
            return Ok(Rc::clone(font));
        }
        doc.budget.spend(fonts_dict.0.len() as u64 / 64 + 1)?;
        let Some(value) = fonts_dict.get(name) else {
            return Ok(Rc::new(Font::standard()));
        };
        let number = match value {
            Obj::Ref(number, _) => Some(*number),
            _ => None,
        };
        let font = match number.and_then(|number| self.by_number.get(&number)) {
            Some(font) => Rc::clone(font),
            None => {
                let font = Rc::new(fonts::load(doc, value.clone())?);
                if let Some(number) = number
                    && self.kept < KEEP_FONTS
                {
                    self.by_number.insert(number, Rc::clone(&font));
                    self.kept += 1;
                }
                font
            }
        };
        if self.kept < KEEP_FONTS
            && let Some(names) = self.by_name.last_mut()
        {
            names.insert(name.to_vec(), Rc::clone(&font));
            self.kept += 1;
        }
        Ok(font)
    }
}
