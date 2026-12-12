//! A deterministic PDF writer for core's tests: classic tables and
//! cross-reference streams, object streams, link annotations, encryption
//! dictionaries and the broken forms the reader must refuse or recover
//! (docs/guidelines/envelopes.md E10; docs/guidelines/text.md T4, T6).
//! Std and `miniz_oxide` only: the unit tests in core/src/document/pdf/
//! and the integration tests share it through `support`.

/// A PDF being written: its bytes and where each object starts.
pub struct Pdf {
    out: Vec<u8>,
    offsets: Vec<(u32, usize)>,
    members: Vec<(u32, u32, u32)>,
}

impl Default for Pdf {
    fn default() -> Self {
        Self::new()
    }
}

impl Pdf {
    pub fn new() -> Self {
        Self {
            out: b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec(),
            offsets: Vec::new(),
            members: Vec::new(),
        }
    }

    pub fn raw(&mut self, bytes: &[u8]) -> &mut Self {
        self.out.extend_from_slice(bytes);
        self
    }

    /// Declares `number` the `index`th member of object stream `stream`,
    /// whatever that stream holds.
    pub fn member(&mut self, number: u32, stream: u32, index: u32) -> &mut Self {
        self.members.push((number, stream, index));
        self
    }

    pub fn object(&mut self, number: u32, body: &str) -> &mut Self {
        self.offsets.push((number, self.out.len()));
        self.out
            .extend_from_slice(format!("{number} 0 obj\n{body}\nendobj\n").as_bytes());
        self
    }

    pub fn stream(&mut self, number: u32, dict: &str, data: &[u8]) -> &mut Self {
        self.offsets.push((number, self.out.len()));
        let head = format!(
            "{number} 0 obj\n<< {dict} /Length {} >>\nstream\n",
            data.len()
        );
        self.out.extend_from_slice(head.as_bytes());
        self.out.extend_from_slice(data);
        self.out.extend_from_slice(b"\nendstream\nendobj\n");
        self
    }

    /// An object stream `number` holding `members`, Flate compressed.
    pub fn object_stream(&mut self, number: u32, members: &[(u32, String)]) -> &mut Self {
        let mut head = String::new();
        let mut body = String::new();
        for (index, (member, text)) in members.iter().enumerate() {
            head.push_str(&format!("{member} {} ", body.len()));
            body.push_str(text);
            body.push('\n');
            self.members.push((*member, number, index as u32));
        }
        let data = deflate(format!("{head}{body}").as_bytes());
        let dict = format!(
            "/Type /ObjStm /N {} /First {} /Filter /FlateDecode",
            members.len(),
            head.len()
        );
        self.stream(number, &dict, &data)
    }

    fn size(&self) -> u32 {
        let direct = self.offsets.iter().map(|(number, _)| *number);
        let held = self.members.iter().map(|(number, _, _)| *number);
        direct.chain(held).max().unwrap_or(0) + 1
    }

    fn offset(&self, number: u32) -> Option<usize> {
        self.offsets
            .iter()
            .rev()
            .find(|(at, _)| *at == number)
            .map(|(_, offset)| *offset)
    }

    /// A classic table over every object written; `trailer` is given the
    /// table's own offset, for a `/Prev` that points back at it.
    pub fn classic_with(&mut self, trailer: impl Fn(usize) -> String) -> Vec<u8> {
        let start = self.out.len();
        let size = self.size();
        let mut table = format!("xref\n0 {size}\n0000000000 65535 f \n");
        for number in 1..size {
            table.push_str(&match self.offset(number) {
                Some(offset) => format!("{offset:010} 00000 n \n"),
                None => "0000000000 65535 f \n".to_owned(),
            });
        }
        let extra = trailer(start);
        table.push_str(&format!(
            "trailer\n<< /Size {size} {extra} >>\nstartxref\n{start}\n%%EOF\n"
        ));
        self.out.extend_from_slice(table.as_bytes());
        std::mem::take(&mut self.out)
    }

    pub fn classic(&mut self, trailer: &str) -> Vec<u8> {
        self.classic_with(|_| trailer.to_owned())
    }

    /// A cross-reference stream as object `number`, packed with a PNG Up
    /// predictor and Flate, then `startxref`.
    pub fn xref_stream(&mut self, number: u32, trailer: &str) -> Vec<u8> {
        let start = self.out.len();
        self.offsets.push((number, start));
        let size = self.size();
        let mut rows = Vec::new();
        let mut previous = [0u8; 7];
        for at in 0..size {
            let row: [u8; 7] = match (self.offset(at), self.members.iter().find(|m| m.0 == at)) {
                (Some(offset), _) => pack(1, offset as u32, 0),
                (None, Some((_, stream, index))) => pack(2, *stream, *index as u16),
                (None, None) => pack(0, 0, 0xffff),
            };
            rows.push(2);
            rows.extend(
                row.iter()
                    .zip(previous)
                    .map(|(byte, up)| byte.wrapping_sub(up)),
            );
            previous = row;
        }
        let data = deflate(&rows);
        let head = format!(
            "{number} 0 obj\n<< /Type /XRef /Size {size} /W [1 4 2] {trailer} /Filter /FlateDecode \
             /DecodeParms << /Predictor 12 /Columns 7 >> /Length {} >>\nstream\n",
            data.len()
        );
        self.out.extend_from_slice(head.as_bytes());
        self.out.extend_from_slice(&data);
        self.out.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{start}\n%%EOF\n").as_bytes(),
        );
        std::mem::take(&mut self.out)
    }
}

fn pack(kind: u8, value: u32, extra: u16) -> [u8; 7] {
    let [a, b, c, d] = value.to_be_bytes();
    let [e, f] = extra.to_be_bytes();
    [kind, a, b, c, d, e, f]
}

pub fn deflate(data: &[u8]) -> Vec<u8> {
    miniz_oxide::deflate::compress_to_vec_zlib(data, 6)
}

/// A zlib stream that inflates to `length` zero bytes from a few: one
/// literal, then fixed-Huffman copies of 258 bytes at distance 1.
pub fn bomb(length: usize) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.push(1, 1);
    bits.push(1, 2);
    bits.code(0b0011_0000, 8);
    let mut written = 1;
    while written < length {
        bits.code(0b1100_0101, 8);
        bits.code(0, 5);
        written += 258;
    }
    bits.code(0, 7);
    let mut out = vec![0x78, 0x01];
    out.extend(bits.done());
    out.extend([0, 0, 0, 1]);
    out
}

#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    used: u32,
}

impl Bits {
    /// `value`'s low `count` bits, least significant first.
    fn push(&mut self, value: u32, count: u32) {
        for bit in 0..count {
            if self.used.is_multiple_of(8) {
                self.bytes.push(0);
            }
            if value >> bit & 1 == 1
                && let Some(last) = self.bytes.last_mut()
            {
                *last |= 1 << (self.used % 8);
            }
            self.used += 1;
        }
    }

    /// A Huffman code, most significant bit first.
    fn code(&mut self, value: u32, count: u32) {
        for bit in (0..count).rev() {
            self.push(value >> bit & 1, 1);
        }
    }

    fn done(self) -> Vec<u8> {
        self.bytes
    }
}

const CATALOG: &str = "<< /Type /Catalog /Pages 2 0 R >>";
const PAGE: &str = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 3 0 R >>";
const CONTENT: &[u8] = b"BT /F1 24 Tf 72 720 Td (A page) Tj ET";

fn kids(first: u32, count: u32) -> String {
    (first..first + count)
        .map(|number| format!("{number} 0 R"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `count` pages in one flat tree, with a classic table.
pub fn pages(count: u32) -> Vec<u8> {
    pages_with(count, "/Root 1 0 R")
}

pub fn pages_with(count: u32, trailer: &str) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.object(1, CATALOG);
    pdf.object(
        2,
        &format!(
            "<< /Type /Pages /Kids [{}] /Count {count} >>",
            kids(4, count)
        ),
    );
    pdf.stream(3, "", CONTENT);
    for page in 0..count {
        pdf.object(4 + page, PAGE);
    }
    pdf.classic(trailer)
}

/// `count` pages whose tree and pages sit in an object stream, under a
/// cross-reference stream.
pub fn compressed(count: u32) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.object(1, CATALOG);
    pdf.stream(3, "", CONTENT);
    let mut members = vec![(
        2,
        format!(
            "<< /Type /Pages /Kids [{}] /Count {count} >>",
            kids(10, count)
        ),
    )];
    members.extend((0..count).map(|page| (10 + page, PAGE.to_owned())));
    pdf.object_stream(5, &members);
    pdf.xref_stream(6, "/Root 1 0 R")
}

/// One page whose annotations are `annotations`, each an annotation
/// dictionary's body.
pub fn annotated(annotations: &[&str]) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.object(1, CATALOG);
    pdf.object(2, "<< /Type /Pages /Kids [4 0 R] /Count 1 >>");
    pdf.stream(3, "", CONTENT);
    let first = 10;
    pdf.object(
        4,
        &format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 3 0 R /Annots [{}] >>",
            kids(first, annotations.len() as u32)
        ),
    );
    for (at, body) in annotations.iter().enumerate() {
        pdf.object(first + at as u32, &format!("<< /Type /Annot {body} >>"));
    }
    pdf.classic("/Root 1 0 R")
}

/// A link annotation's body opening `address`.
pub fn uri(address: &str) -> String {
    format!("/Subtype /Link /Rect [72 700 200 720] /A << /S /URI /URI ({address}) >>")
}

/// `count` pages with an encryption dictionary in the trailer: its pages
/// still count, its strings and streams would need a key.
pub fn encrypted(count: u32) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.object(1, CATALOG);
    pdf.object(
        2,
        &format!(
            "<< /Type /Pages /Kids [{}] /Count {count} >>",
            kids(10, count)
        ),
    );
    pdf.stream(3, "", CONTENT);
    pdf.object(
        4,
        "<< /Filter /Standard /V 2 /R 3 /Length 128 /P -4 /O <00> /U <00> >>",
    );
    for page in 0..count {
        pdf.object(10 + page, PAGE);
    }
    pdf.classic("/Root 1 0 R /Encrypt 4 0 R /ID [<01> <01>]")
}

/// An encrypted file whose page tree is inside an object stream that only
/// a key would open.
pub fn sealed_tree() -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.object(1, CATALOG);
    pdf.object(
        4,
        "<< /Filter /Standard /V 2 /R 3 /Length 128 /P -4 /O <00> /U <00> >>",
    );
    let noise: Vec<u8> = (0..512u32).map(|at| (at * 167 + 13) as u8).collect();
    pdf.stream(
        5,
        "/Type /ObjStm /N 1 /First 4 /Filter /FlateDecode",
        &noise,
    );
    pdf.member(2, 5, 0);
    pdf.xref_stream(6, "/Root 1 0 R /Encrypt 4 0 R /ID [<01> <01>]")
}
