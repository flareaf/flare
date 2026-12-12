//! A real one-block JPEG exercises the passive input rules (E2, F2).

use super::normalize;

fn segment(jpeg: &mut Vec<u8>, code: u8, payload: &[u8]) {
    jpeg.extend_from_slice(&[0xff, code]);
    jpeg.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    jpeg.extend_from_slice(payload);
}

pub(in crate::media::photos) fn picture(side: u16) -> Vec<u8> {
    let mut jpeg = vec![0xff, 0xd8];
    segment(&mut jpeg, 0xe1, b"metadata");
    let mut quantization = [1; 65];
    quantization[0] = 0;
    segment(&mut jpeg, 0xdb, &quantization);
    let [hi, lo] = side.to_be_bytes();
    segment(&mut jpeg, 0xc0, &[8, hi, lo, hi, lo, 1, 1, 0x11, 0]);
    let mut one_code = [0; 18];
    one_code[1] = 1;
    segment(&mut jpeg, 0xc4, &one_code);
    one_code[0] = 0x10;
    segment(&mut jpeg, 0xc4, &one_code);
    segment(&mut jpeg, 0xda, &[1, 1, 0, 0, 63, 0]);
    jpeg.extend_from_slice(&[0x3f, 0xff, 0xd9]);
    jpeg
}

#[test]
fn normalizes_metadata_but_does_not_change_image_data() {
    let mut jpeg = picture(1);
    let original = jpeg.clone();
    assert!(normalize(&mut jpeg));
    assert_eq!(&jpeg[2..14], &[0xff, 0xfe, 0, 10, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(&jpeg[14..], &original[14..]);
}

#[test]
fn rejects_overlarge_rasters_and_trailing_or_truncated_payloads() {
    assert!(!normalize(&mut picture(513)));
    let mut jpeg = picture(1);
    jpeg.push(0);
    assert!(!normalize(&mut jpeg));
    jpeg.truncate(jpeg.len() - 2);
    assert!(!normalize(&mut jpeg));
}
