//! Original attachment rewriting (frontend decision 35, wireframe 9.2;
//! docs/guidelines/envelopes.md E2).

use flare_core::strip::{Format, StripError, Stripper};

fn collect<'a>(
    format: Format,
    chunks: impl IntoIterator<Item = &'a mut [u8]>,
) -> Result<Vec<u8>, StripError> {
    let mut stripper = Stripper::new(format);
    let mut output = Vec::new();
    let mut received = 0;
    for chunk in chunks {
        received += chunk.len();
        stripper.feed(chunk, |bytes| {
            output.extend_from_slice(bytes);
            Ok(())
        })?;
        assert!(output.len() <= received);
        assert!(
            received - output.len() < 8,
            "only hold an incomplete header"
        );
    }
    stripper.finish()?;
    assert_eq!(output.len(), received);
    Ok(output)
}

fn verify(format: Format, input: &[u8], expected: &[u8]) {
    for chunk_size in [1, 7, 4096] {
        let mut input = input.to_vec();
        let result = collect(format, input.chunks_mut(chunk_size));
        assert_eq!(result.as_deref(), Ok(expected), "chunk size {chunk_size}");
    }
    for cut in 0..=input.len() {
        let mut input = input.to_vec();
        let (left, right) = input.split_at_mut(cut);
        let result = collect(format, [left, right]);
        assert_eq!(result.as_deref(), Ok(expected), "cut at {cut}");
    }
}

fn tiff_entry(tiff: &mut Vec<u8>, tag: u16, kind: u16, count: u32, value: [u8; 4]) {
    tiff.extend(tag.to_le_bytes());
    tiff.extend(kind.to_le_bytes());
    tiff.extend(count.to_le_bytes());
    tiff.extend(value);
}

fn gps_tiff() -> Vec<u8> {
    let mut tiff = b"II*\0\x08\0\0\0\x01\0".to_vec();
    tiff_entry(&mut tiff, 0x8825, 4, 1, 26u32.to_le_bytes());
    tiff.extend([0; 4]); // End of IFD0; GPS IFD starts at offset 26.
    tiff.extend(5u16.to_le_bytes());
    tiff_entry(&mut tiff, 0, 1, 4, [2, 3, 0, 0]);
    tiff_entry(&mut tiff, 1, 2, 2, *b"N\0\0\0");
    tiff_entry(&mut tiff, 2, 5, 3, 92u32.to_le_bytes());
    tiff_entry(&mut tiff, 3, 2, 2, *b"E\0\0\0");
    tiff_entry(&mut tiff, 4, 5, 3, 116u32.to_le_bytes());
    tiff.extend([0; 4]);
    for value in [52u32, 22, 12, 4, 53, 24] {
        tiff.extend(value.to_le_bytes());
        tiff.extend(1u32.to_le_bytes());
    }
    tiff
}

fn jpeg_segment(jpeg: &mut Vec<u8>, marker: u8, payload: &[u8]) {
    jpeg.extend([0xff, marker]);
    jpeg.extend(u16::try_from(payload.len() + 2).unwrap().to_be_bytes());
    jpeg.extend(payload);
}

#[test]
fn jpeg_strips_gps_and_iptc_even_between_progressive_scans() {
    let mut input = vec![0xff, 0xd8];
    let mut expected = input.clone();
    let mut exif = b"Exif\0\0".to_vec();
    exif.extend(gps_tiff());
    jpeg_segment(&mut input, 0xe1, &exif);
    jpeg_segment(&mut expected, 0xfe, &vec![0; exif.len()]);

    for bytes in [&mut input, &mut expected] {
        jpeg_segment(bytes, 0xe2, b"ICC_PROFILE\0\x01\x01display color profile");
        let mut quantization = [16; 65];
        quantization[0] = 0;
        jpeg_segment(bytes, 0xdb, &quantization);
        jpeg_segment(bytes, 0xc2, &[8, 0, 1, 0, 1, 1, 1, 0x11, 0]);
        jpeg_segment(bytes, 0xda, &[1, 1, 0, 0, 0, 0]);
        // A stuffed FF and RST0 within the scan must not start a header.
        bytes.extend([0x30, 0xff, 0, 0xe1, 0xff, 0xd0, 0x40, 0xff]);
    }
    const XMP: &[u8] = b"http://ns.adobe.com/xap/1.0/\0GPS=+52.37+004.89/";
    const IPTC: &[u8] = b"Photoshop 3.0\0Camera model and location";
    jpeg_segment(&mut input, 0xe1, XMP);
    jpeg_segment(&mut input, 0xed, IPTC);
    jpeg_segment(&mut expected, 0xfe, &[0; XMP.len()]);
    jpeg_segment(&mut expected, 0xfe, &[0; IPTC.len()]);
    for bytes in [&mut input, &mut expected] {
        jpeg_segment(bytes, 0xda, &[1, 1, 0, 1, 63, 0]);
        bytes.extend([0x20, 0xff, 0, 0xed, 0xff, 0xd9]);
    }
    verify(Format::Jpeg, &input, &expected);
}

fn png_crc(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let low_bit = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xedb8_8320 & low_bit);
        }
    }
    !crc
}

fn png_chunk(png: &mut Vec<u8>, kind: &[u8; 4], payload: &[u8]) {
    png.extend(u32::try_from(payload.len()).unwrap().to_be_bytes());
    let start = png.len();
    png.extend(kind);
    png.extend(payload);
    png.extend(png_crc(&png[start..]).to_be_bytes());
}

fn png_header() -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png_chunk(&mut png, b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
    png
}

// Zlib stream for one RGB pixel and its no-filter byte, all zero.
const PIXEL: &[u8] = &[0x78, 1, 1, 4, 0, 0xfb, 0xff, 0, 0, 0, 0, 0, 4, 0, 1];

#[test]
fn png_strips_exif_and_text_preserving_color_alpha_and_pixel_bytes() {
    assert_eq!(png_crc(b"IEND"), 0xae42_6082);
    let mut input = png_header();
    let mut expected = input.clone();
    let gps = gps_tiff();
    const TEXT: &[u8] = b"GPS\0+52.37+004.89/";
    let icc = b"Display profile\0\0\x78\x01opaque-profile";
    png_chunk(&mut input, b"eXIf", &gps);
    png_chunk(&mut expected, b"flRm", &vec![0; gps.len()]);
    png_chunk(&mut input, b"tEXt", TEXT);
    png_chunk(&mut expected, b"flRm", &[0; TEXT.len()]);
    for png in [&mut input, &mut expected] {
        // iCCP and tRNS share the first type byte of types being redacted.
        png_chunk(png, b"iCCP", icc);
        png_chunk(png, b"gAMA", &45455u32.to_be_bytes());
        png_chunk(png, b"tRNS", &[0; 6]);
        png_chunk(png, b"IDAT", &PIXEL[..7]);
        png_chunk(png, b"IDAT", &PIXEL[7..]);
    }
    const INTERNATIONAL: &[u8] = b"GPS\0\0\0en\0Location\0+52.37+004.89/";
    const COMPRESSED: &[u8] = b"Camera\0\0\x78\x01opaque-text";
    png_chunk(&mut input, b"iTXt", INTERNATIONAL);
    png_chunk(&mut input, b"zTXt", COMPRESSED);
    png_chunk(&mut expected, b"flRm", &[0; INTERNATIONAL.len()]);
    png_chunk(&mut expected, b"flRm", &[0; COMPRESSED.len()]);
    png_chunk(&mut input, b"IEND", &[]);
    png_chunk(&mut expected, b"IEND", &[]);
    verify(Format::Png, &input, &expected);
}

fn video_box(kind: &[u8; 4], payload: &[u8], large: bool) -> Vec<u8> {
    let size = payload.len() + if large { 16 } else { 8 };
    let mut bytes = Vec::with_capacity(size);
    let small = if large {
        1
    } else {
        u32::try_from(size).unwrap()
    };
    bytes.extend(small.to_be_bytes());
    bytes.extend(kind);
    if large {
        bytes.extend(u64::try_from(size).unwrap().to_be_bytes());
    }
    bytes.extend(payload);
    bytes
}

#[test]
fn mp4_strips_top_and_nested_metadata_without_moving_media_or_offsets() {
    let mut input = video_box(b"ftyp", b"isom\0\0\0\0isom", false);
    let offset = u32::try_from(input.len() + 8).unwrap();
    let samples = video_box(b"meta", b"a box-like byte pattern in the media", false);
    input.extend(video_box(b"mdat", &samples, false));
    let mut expected = input.clone();
    let mut offset_payload = vec![0, 0, 0, 0, 0, 0, 0, 1];
    offset_payload.extend(offset.to_be_bytes());
    let stco = video_box(b"stco", &offset_payload, false);
    let stbl = video_box(b"stbl", &stco, false);
    let minf = video_box(b"minf", &stbl, false);
    let mdia = video_box(b"mdia", &minf, false);
    let mvhd = video_box(b"mvhd", b"unchanged header", false);
    let location = video_box(b"\xa9xyz", b"+52.37+004.89/", false);
    const TRACK_DATA: &[u8] = b"\0\0\0\0Camera in meta full box";
    const ROOT_DATA: &[u8] = b"\0\0\0\0top-level metadata";
    for (bytes, scrubbed) in [(&mut input, false), (&mut expected, true)] {
        let mut movie = mvhd.clone();
        let mut track = mdia.clone();
        if scrubbed {
            movie.extend(video_box(b"free", &vec![0; location.len()], false));
            track.extend(video_box(b"free", &[0; TRACK_DATA.len()], true));
            bytes.extend(video_box(b"free", &[0; ROOT_DATA.len()], false));
        } else {
            movie.extend(video_box(b"udta", &location, false));
            track.extend(video_box(b"meta", TRACK_DATA, true));
            bytes.extend(video_box(b"meta", ROOT_DATA, false));
        }
        movie.extend(video_box(b"trak", &track, false));
        bytes.extend(video_box(b"moov", &movie, true));
    }
    verify(Format::Mp4, &input, &expected);
}

#[test]
fn mp4_only_accepts_size_to_end_for_top_level_media() {
    let mut input = video_box(b"ftyp", b"qt  \0\0\0\0", false);
    let opaque = b"\0\0\0\0mdat\0\0\0\x10metaopaque!!";
    input.extend(opaque);
    verify(Format::Mp4, &input, &input);
    for mut bad in [b"\0\0\0\0udta".to_vec(), video_box(b"moov", opaque, false)] {
        assert_eq!(
            collect(Format::Mp4, bad.chunks_mut(1)),
            Err(StripError::Malformed),
        );
    }
}

#[test]
fn truncated_and_inconsistent_structures_are_refused() {
    let mut png = png_header();
    png_chunk(&mut png, b"IDAT", PIXEL);
    png_chunk(&mut png, b"IEND", &[]);
    let mut corrupt_crc = png.clone();
    *corrupt_crc.last_mut().unwrap() ^= 1;
    let mut video = video_box(b"meta", b"GPS location", true);
    video.pop();
    let outside_parent = video_box(b"moov", b"\0\0\0\x40meta", false);
    let mut overflow = video_box(b"free", &[], false);
    overflow.extend(b"\0\0\0\x01mdat");
    overflow.extend(u64::MAX.to_be_bytes());
    let mut trailing_jpeg = b"\xff\xd8\xff\xda\x00\x08\x01\x01\x00\x00\x3f\x00\xff\xd9".to_vec();
    trailing_jpeg.extend(b"trailing Exif");
    for (format, bytes) in [
        (Format::Jpeg, b"\xff\xd8\xff\xe1\x00\x01".as_slice()),
        (Format::Jpeg, b"\xff\xd8\xff\xda\x00\x02\xff\xd9".as_slice()),
        (
            Format::Jpeg,
            b"\xff\xd8\xff\xda\x00\x08\x01\x01\x00\x00\x3f\x00\xff".as_slice(),
        ),
        (Format::Jpeg, b"\xff\xd8\xff\xe1\x00\x14Exif".as_slice()),
        (Format::Jpeg, trailing_jpeg.as_slice()),
        (Format::Png, &png[..png.len() - 1]),
        (Format::Png, corrupt_crc.as_slice()),
        (Format::Mp4, &video[..14]),
        (Format::Mp4, video.as_slice()),
        (Format::Mp4, outside_parent.as_slice()),
        (Format::Mp4, overflow.as_slice()),
    ] {
        for chunk_size in [1, 7, 4096] {
            let mut input = bytes.to_vec();
            assert_eq!(
                collect(format, input.chunks_mut(chunk_size)),
                Err(StripError::Malformed),
                "{format:?} with {chunk_size}-byte chunks: {bytes:?}",
            );
        }
    }
}

#[test]
fn unsupported_originals_are_opaque_and_sink_errors_end_the_stream() {
    assert_eq!(Format::for_type("image/jpeg"), Format::Jpeg);
    assert_eq!(Format::for_type("image/png"), Format::Png);
    assert_eq!(Format::for_type("video/mp4"), Format::Mp4);
    assert_eq!(Format::for_type("video/quicktime"), Format::Mp4);
    assert_eq!(Format::for_type("text/html"), Format::None);
    let html = b"<script>fn main() {}</script>\xff\xe1";
    verify(Format::None, html, html);

    let mut stripper = Stripper::new(Format::Png);
    let mut png = png_header();
    png.extend([0, 0]); // A partial chunk header is held when the sink fails.
    assert_eq!(
        stripper.feed(&mut png, |_| Err(StripError::Write)),
        Err(StripError::Write),
    );
    assert_eq!(
        stripper.feed(&mut [18], |_| unreachable!()),
        Err(StripError::Write),
    );
    assert_eq!(stripper.finish(), Err(StripError::Write));
}
