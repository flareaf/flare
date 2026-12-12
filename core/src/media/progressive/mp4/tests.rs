//! Fast-start, codec and self-containment checks on synthetic MP4 openings
//! (docs/guidelines/app.md F8; envelopes.md E12).

use super::codecs;

fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    bx(kind, &[&[0, 0, 0, 0], body].concat())
}

fn dref(flag: u8) -> Vec<u8> {
    let entry = full(b"url ", &[]);
    let mut entry = entry;
    entry[11] = flag;
    bx(
        b"dinf",
        &full(b"dref", &[&1u32.to_be_bytes()[..], &entry].concat()),
    )
}

fn trak(handler: &[u8; 4], entry: Vec<u8>, flag: u8) -> Vec<u8> {
    let stsd = full(b"stsd", &[&1u32.to_be_bytes()[..], &entry].concat());
    let minf = bx(b"minf", &[dref(flag), bx(b"stbl", &stsd)].concat());
    let hdlr = full(b"hdlr", &[&[0; 4][..], handler, &[0; 12]].concat());
    bx(b"trak", &bx(b"mdia", &[hdlr, minf].concat()))
}

/// A whole High-profile record: NAL lengths of four bytes, one SPS, one PPS.
const AVCC: &[u8] = &[
    1, 0x64, 0x00, 0x1f, 0xff, 0xe1, 0, 4, 0x67, 0x64, 0x00, 0x1f, 1, 0, 2, 0x68, 0xee,
];

fn avc1_with(avcc: &[u8]) -> Vec<u8> {
    bx(b"avc1", &[&[0; 78][..], &bx(b"avcC", avcc)].concat())
}

fn avc1() -> Vec<u8> {
    avc1_with(AVCC)
}

fn mp4a(audio_object: u8) -> Vec<u8> {
    mp4a_with(&[audio_object << 3, 0x10])
}

/// An `mp4a` entry carrying `asc` as its AudioSpecificConfig.
fn mp4a_with(asc: &[u8]) -> Vec<u8> {
    let specific = [&[0x05, asc.len() as u8][..], asc].concat();
    let config = [
        &[0x04, (13 + specific.len()) as u8, 0x40][..],
        &[0x15; 12],
        &specific,
    ]
    .concat();
    let es = [&[0x03, (3 + config.len()) as u8, 0, 1, 0][..], &config].concat();
    bx(b"mp4a", &[&[0; 28][..], &full(b"esds", &es)].concat())
}

/// AAC-LC needs its whole AudioSpecificConfig in the authenticated
/// prefix; anything less, or any other configuration, plays whole.
#[test]
fn incomplete_aac_configuration_plays_once_cached() {
    let with = |asc: &[u8]| {
        codecs(&file(&[movie(&[
            trak(b"vide", avc1(), 1),
            trak(b"soun", mp4a_with(asc), 1),
        ])]))
    };
    // 44.1 kHz by index, stereo; then 44.1 kHz given explicitly.
    assert!(with(&[0x12, 0x10]).is_some());
    assert!(with(&[0x17, 0x80, 0x56, 0x22, 0x10]).is_some());
    let cases: [&[u8]; 8] = [
        // Object type 2 alone, as the review found accepted.
        &[0x10],
        // A reserved frequency index, an explicit zero frequency, an
        // explicit frequency cut short.
        &[0x16, 0x90],
        &[0x17, 0x80, 0x00, 0x00, 0x10],
        &[0x17, 0x80, 0x56],
        // No channel configuration, and one from a program config.
        &[0x12],
        &[0x12, 0x00],
        // A core coder, then an extension flag.
        &[0x12, 0x12],
        &[0x12, 0x11],
    ];
    for (index, asc) in cases.iter().enumerate() {
        assert_eq!(with(asc), None, "case {index}");
    }
}

fn movie(tracks: &[Vec<u8>]) -> Vec<u8> {
    let mut body = full(b"mvhd", &[0; 96]);
    for track in tracks {
        body.extend_from_slice(track);
    }
    bx(b"moov", &body)
}

fn file(parts: &[Vec<u8>]) -> Vec<u8> {
    [bx(b"ftyp", b"isom\0\0\0\0isomavc1")]
        .iter()
        .chain(parts)
        .flatten()
        .copied()
        .collect()
}

#[test]
fn fast_start_h264_with_aac_lc_names_both_codecs() {
    let moov = movie(&[trak(b"vide", avc1(), 1), trak(b"soun", mp4a(2), 1)]);
    let opening = file(&[moov, bx(b"mdat", &[0; 64])]);
    assert_eq!(
        codecs(&opening).as_deref(),
        Some("video/mp4; codecs=\"avc1.64001f, mp4a.40.2\"")
    );
    // The prefix may end inside mdat: its header is never read as whole.
    assert!(codecs(&opening[..opening.len() - 10]).is_some());
    let silent = file(&[movie(&[trak(b"vide", avc1(), 1)])]);
    assert_eq!(
        codecs(&silent).as_deref(),
        Some("video/mp4; codecs=\"avc1.64001f\"")
    );
}

#[test]
fn anything_the_device_may_not_get_whole_plays_once_cached() {
    let video = || trak(b"vide", avc1(), 1);
    let cases = [
        // moov after mdat: not fast start.
        file(&[bx(b"mdat", &[0; 8]), movie(&[video()])]),
        // A moov cut by the end of the authenticated prefix.
        file(&[movie(&[video()])])[..60].to_vec(),
        // No ftyp first.
        movie(&[video()]),
        // Fragments.
        file(&[movie(&[video(), bx(b"mvex", &[])])]),
        // Another track kind, a second video, HE-AAC, external data.
        file(&[movie(&[video(), trak(b"text", avc1(), 1)])]),
        file(&[movie(&[video(), video()])]),
        file(&[movie(&[video(), trak(b"soun", mp4a(5), 1)])]),
        file(&[movie(&[trak(b"vide", avc1(), 0)])]),
        // Encrypted entry and no video at all.
        file(&[movie(&[trak(b"vide", bx(b"encv", &[0; 90]), 1)])]),
        file(&[movie(&[trak(b"soun", mp4a(2), 1)])]),
    ];
    for (index, opening) in cases.iter().enumerate() {
        assert_eq!(codecs(opening), None, "case {index}");
    }
}

/// An opening whose decoder setup is cut short or whose brand is missing
/// cannot start a decoder from the prefix: it plays whole.
#[test]
fn incomplete_initialization_plays_once_cached() {
    let with = |avcc: &[u8]| file(&[movie(&[trak(b"vide", avc1_with(avcc), 1)])]);
    let mut extended = AVCC.to_vec();
    extended.extend_from_slice(&[0xfd, 0xf8, 0xf8, 0]);
    assert!(codecs(&with(&extended)).is_some(), "the High extension");
    let mut reserved = AVCC.to_vec();
    reserved[4] = 0xfe;
    let mut no_sps = AVCC.to_vec();
    no_sps[5] = 0xe0;
    let mut long_sps = AVCC.to_vec();
    long_sps[7] = 9;
    let mut wrong_nal = AVCC.to_vec();
    wrong_nal[8] = 0x68;
    let mut no_pps = AVCC.to_vec();
    no_pps[12] = 0;
    let cases = [
        // The first four bytes alone, as the review found accepted.
        with(&AVCC[..4]),
        with(&AVCC[..5]),
        // A three-byte NAL length, no SPS, an SPS longer than the record,
        // a PPS where the SPS goes, no PPS, a cut PPS, stray bytes after.
        with(&reserved),
        with(&no_sps),
        with(&long_sps),
        with(&wrong_nal),
        with(&no_pps),
        with(&AVCC[..AVCC.len() - 1]),
        with(&[AVCC, &[0xfd]].concat()),
        // An empty ftyp, and one with a broken compatible brand.
        [bx(b"ftyp", &[]), movie(&[trak(b"vide", avc1(), 1)])].concat(),
        [
            bx(b"ftyp", b"isom\0\0\0\0avc"),
            movie(&[trak(b"vide", avc1(), 1)]),
        ]
        .concat(),
    ];
    for (index, opening) in cases.iter().enumerate() {
        assert_eq!(codecs(opening), None, "case {index}");
    }
}

#[test]
fn lengths_are_checked_not_trusted() {
    let mut huge = bx(b"ftyp", b"isom");
    huge.extend_from_slice(&1u32.to_be_bytes());
    huge.extend_from_slice(b"moov");
    huge.extend_from_slice(&u64::MAX.to_be_bytes());
    assert_eq!(codecs(&huge), None);
    let mut short = bx(b"ftyp", b"isom");
    short.extend_from_slice(&[0, 0, 0, 4]);
    short.extend_from_slice(b"moov");
    assert_eq!(codecs(&short), None);
}
