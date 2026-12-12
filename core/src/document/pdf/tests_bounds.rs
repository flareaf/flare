//! The reader's work bounds that hostile files press on: the bytes a
//! call's streams read and decode together, filtered or not, truncated
//! predictor rows, and the fuel a recovery scan and an inflate's input
//! spend (docs/guidelines/envelopes.md E10; docs/guidelines/text.md T6).

#![allow(clippy::unwrap_used, clippy::panic)]

use super::decode::predict;
use super::lexer::{Budget, Dict, Obj};
use super::{Limits, PdfError, PdfFacts, inspect, inspect_with};
use crate::support::pdf::Pdf;

const MIB: usize = 1024 * 1024;

fn one_page() -> Result<PdfFacts, PdfError> {
    Ok(PdfFacts {
        pages: 1,
        protected: false,
    })
}

/// An object stream holding `number` as `body`, padded to about 1 MiB
/// once inflated.
fn padded(pdf: &mut Pdf, stream: u32, number: u32, body: &str) {
    pdf.object_stream(stream, &[(number, format!("{body}{}", " ".repeat(MIB)))]);
}

#[test]
fn streams_decode_within_one_allowance() {
    let mut pdf = Pdf::new();
    padded(&mut pdf, 5, 1, "<< /Type /Catalog /Pages 2 0 R >>");
    padded(&mut pdf, 6, 2, "<< /Type /Pages /Kids [10 0 R] /Count 1 >>");
    padded(&mut pdf, 7, 10, "<< /Type /Page /Parent 2 0 R >>");
    let file = pdf.xref_stream(8, "/Root 1 0 R");
    let facts = Ok(PdfFacts {
        pages: 1,
        protected: false,
    });
    assert_eq!(inspect(file.as_slice()), facts);
    // Each stream is under its own cap; the three together are not.
    let tight = Limits {
        inflated: 2 * MIB,
        decoded: 2 * MIB + MIB / 2,
        ..Limits::default()
    };
    assert_eq!(
        inspect_with(file.as_slice(), tight),
        Err(PdfError::TooLarge)
    );
    let roomy = Limits {
        decoded: 4 * MIB,
        ..tight
    };
    assert_eq!(inspect_with(file.as_slice(), roomy), facts);
}

#[test]
fn truncated_predictor_row_is_malformed() {
    let params = Dict(vec![
        (b"Predictor".to_vec(), Obj::Int(12)),
        (b"Columns".to_vec(), Obj::Int(4)),
    ]);
    let budget = Budget::new(Limits::default());
    // Up, then Paeth over three rows, undone in place.
    assert_eq!(
        predict(
            &params,
            vec![2, 1, 2, 3, 4, 2, 1, 1, 1, 1, 4, 1, 1, 1, 1],
            &budget
        ),
        Ok(vec![1, 2, 3, 4, 2, 3, 4, 5, 3, 4, 5, 6])
    );
    assert_eq!(
        predict(&params, vec![2, 1, 2, 3, 4, 2, 1], &budget),
        Err(PdfError::Malformed)
    );
}

#[test]
fn recovery_scan_spends_fuel_per_byte() {
    let mut file = b"%PDF-1.7\n1 ".to_vec();
    file.extend(vec![b' '; 200_000]);
    let starved = Limits {
        fuel: 100_000,
        ..Limits::default()
    };
    assert_eq!(
        inspect_with(file.as_slice(), starved),
        Err(PdfError::Timeout)
    );
    assert_eq!(inspect(file.as_slice()), Err(PdfError::Malformed));
}

#[test]
fn unfiltered_streams_count_before_they_are_read() {
    let body = format!(
        "2 0 << /Type /Pages /Kids [3 0 R] /Count 1 >>{}",
        " ".repeat(MIB)
    );
    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .stream(5, "/Type /ObjStm /N 1 /First 4", body.as_bytes())
        .member(2, 5, 0)
        .object(3, "<< /Type /Page /Parent 2 0 R >>");
    let file = pdf.xref_stream(6, "/Root 1 0 R");
    assert_eq!(inspect(file.as_slice()), one_page());
    let tight = Limits {
        decoded: MIB / 2,
        ..Limits::default()
    };
    assert_eq!(
        inspect_with(file.as_slice(), tight),
        Err(PdfError::TooLarge)
    );
}

#[test]
fn inflate_spends_on_input_that_yields_nothing() {
    // 200,000 empty stored blocks, 1 MB that inflates to nothing, then the
    // object stream itself in one final stored block.
    let body = b"2 0 << /Type /Pages /Kids [3 0 R] /Count 1 >>";
    let mut data = vec![0x78, 0x01];
    for _ in 0..200_000 {
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0xff, 0xff]);
    }
    let length = body.len() as u16;
    data.push(0x01);
    data.extend_from_slice(&length.to_le_bytes());
    data.extend_from_slice(&(!length).to_le_bytes());
    data.extend_from_slice(body);
    let (mut low, mut high) = (1u32, 0u32);
    for byte in body {
        low = (low + u32::from(*byte)) % 65_521;
        high = (high + low) % 65_521;
    }
    data.extend_from_slice(&(high << 16 | low).to_be_bytes());
    let mut pdf = Pdf::new();
    pdf.object(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .stream(5, "/Type /ObjStm /N 1 /First 4 /Filter /FlateDecode", &data)
        .member(2, 5, 0)
        .object(3, "<< /Type /Page /Parent 2 0 R >>");
    let file = pdf.xref_stream(6, "/Root 1 0 R");
    assert_eq!(inspect(file.as_slice()), one_page());
    // Reading the raw bytes costs about 15,600; inflating them as much again.
    let starved = Limits {
        fuel: 25_000,
        ..Limits::default()
    };
    assert_eq!(
        inspect_with(file.as_slice(), starved),
        Err(PdfError::Timeout)
    );
}
