//! A bounded look at an authenticated MP4 opening: a whole `ftyp`, then a
//! whole fast-start `moov` before any `mdat`, holding one H.264 video track
//! and at most one AAC-LC audio track, each self-contained and clear. It
//! reads only plaintext the first group's commitment and tags verified, and
//! answers the codecs a device must decode (docs/guidelines/app.md F8;
//! docs/guidelines/envelopes.md E12).

/// The `type` attribute a player checks with `canPlayType`, or `None`
/// when the file must play whole first.
pub(crate) fn codecs(prefix: &[u8]) -> Option<String> {
    let mut boxes = Boxes::new(prefix);
    let (kind, brands) = boxes.next()?.ok()?;
    // A major brand and minor version, then whole compatible brands.
    if kind != *b"ftyp" || brands.len() < 8 || brands.len() % 4 != 0 {
        return None;
    }
    for entry in boxes {
        // Any box running past the authenticated prefix is incomplete.
        let (kind, body) = entry.ok()?;
        match &kind {
            b"moov" => return movie(body),
            b"mdat" | b"moof" | b"mfra" | b"sidx" | b"ftyp" => return None,
            _ => (),
        }
    }
    None
}

/// The movie's tracks; fragments, encryption or another track kind need the
/// whole file.
fn movie(moov: &[u8]) -> Option<String> {
    let (mut video, mut audio) = (None, None);
    for entry in Boxes::new(moov) {
        let (kind, body) = entry.ok()?;
        match &kind {
            b"mvex" | b"pssh" => return None,
            b"trak" => match track(body)? {
                Track::Video(codec) if video.is_none() => video = Some(codec),
                Track::Audio(codec) if audio.is_none() => audio = Some(codec),
                _ => return None,
            },
            _ => (),
        }
    }
    let video = video?;
    Some(match audio {
        Some(audio) => format!("video/mp4; codecs=\"{video}, {audio}\""),
        None => format!("video/mp4; codecs=\"{video}\""),
    })
}

enum Track {
    Video(String),
    Audio(&'static str),
}

fn track(trak: &[u8]) -> Option<Track> {
    let media = child(trak, b"mdia")?;
    let handler = full_body(child(media, b"hdlr")?)?.get(4..8)?;
    let info = child(media, b"minf")?;
    self_contained(child(child(info, b"dinf")?, b"dref")?)?;
    let descriptions = full_body(child(child(info, b"stbl")?, b"stsd")?)?;
    let (count, entries) = split(descriptions, 4)?;
    if count != [0, 0, 0, 1] {
        return None;
    }
    let mut entries = Boxes::new(entries);
    let (kind, entry) = entries.next()?.ok()?;
    if entries.next().is_some() {
        return None;
    }
    match (handler, &kind) {
        (b"vide", b"avc1" | b"avc3") => avc(&kind, entry).map(Track::Video),
        (b"soun", b"mp4a") => aac(entry).map(Track::Audio),
        _ => None,
    }
}

/// Every data reference is the file itself: flag 1 on a `url ` entry.
fn self_contained(dref: &[u8]) -> Option<()> {
    let (count, entries) = split(full_body(dref)?, 4)?;
    let mut seen = 0u32;
    for entry in Boxes::new(entries) {
        let (kind, body) = entry.ok()?;
        if kind != *b"url " || body.get(..4)? != [0, 0, 0, 1] {
            return None;
        }
        seen += 1;
    }
    (seen != 0 && count == seen.to_be_bytes()).then_some(())
}

/// `avc1.PPCCLL` from the visual sample entry's `avcC`, once the whole
/// configuration record is present and its declared lengths hold.
fn avc(kind: &[u8; 4], entry: &[u8]) -> Option<String> {
    // A visual sample entry's fixed fields are 78 bytes before its boxes.
    let (_, children) = split(entry, 78)?;
    let config = child(children, b"avcC")?;
    let (&[1, profile, compatibility, level], rest) = config.split_first_chunk::<4>()? else {
        return None;
    };
    avc_config(rest)?;
    let kind = std::str::from_utf8(kind).ok()?;
    Some(format!(
        "{kind}.{profile:02x}{compatibility:02x}{level:02x}"
    ))
}

/// The record after its first four bytes: a NAL length size of 1, 2 or 4,
/// at least one SPS and one PPS of their declared lengths, then nothing or
/// exactly the high-profile extension.
fn avc_config(record: &[u8]) -> Option<()> {
    let (&[size, sps], mut rest) = record.split_first_chunk::<2>()?;
    if size & 0xfc != 0xfc || size & 3 == 2 || sps & 0xe0 != 0xe0 {
        return None;
    }
    parameter_sets(&mut rest, sps & 0x1f, 7)?;
    let (&pps, tail) = rest.split_first()?;
    rest = tail;
    parameter_sets(&mut rest, pps, 8)?;
    if rest.is_empty() {
        return Some(());
    }
    let (&[chroma, luma, depth, ext], mut rest) = rest.split_first_chunk::<4>()?;
    if chroma & 0xfc != 0xfc || luma & 0xf8 != 0xf8 || depth & 0xf8 != 0xf8 {
        return None;
    }
    for _ in 0..ext {
        let (&length, tail) = rest.split_first_chunk::<2>()?;
        let (set, tail) = split(tail, usize::from(u16::from_be_bytes(length)))?;
        set.first()?;
        rest = tail;
    }
    rest.is_empty().then_some(())
}

/// `count` (at least one) length-prefixed NAL units of type `nal`.
fn parameter_sets(bytes: &mut &[u8], count: u8, nal: u8) -> Option<()> {
    if count == 0 {
        return None;
    }
    for _ in 0..count {
        let (&length, tail) = bytes.split_first_chunk::<2>()?;
        let (set, tail) = split(tail, usize::from(u16::from_be_bytes(length)))?;
        if set.first()? & 0x1f != nal {
            return None;
        }
        *bytes = tail;
    }
    Some(())
}

/// Version-0 audio entry whose `esds` names MPEG-4 audio, object type 2.
fn aac(entry: &[u8]) -> Option<&'static str> {
    // Reserved, data reference, then the version: only the plain form.
    if entry.get(8..10)? != [0, 0] {
        return None;
    }
    let (_, children) = split(entry, 28)?;
    let mut rest = full_body(child(children, b"esds")?)?;
    let es = descriptor(&mut rest, 0x03)?;
    let (_, mut es) = split(es, 2)?;
    let (&flags, tail) = es.split_first()?;
    es = tail;
    if flags & 0x80 != 0 {
        es = es.get(2..)?;
    }
    // A URL flag names the stream somewhere else: never self-contained.
    if flags & 0x40 != 0 {
        return None;
    }
    if flags & 0x20 != 0 {
        es = es.get(2..)?;
    }
    let config = descriptor(&mut es, 0x04)?;
    let (&object, tail) = config.split_first()?;
    let mut specific = tail.get(12..)?;
    let audio = descriptor(&mut specific, 0x05)?;
    (object == 0x40 && aac_lc(audio).is_some()).then_some("mp4a.40.2")
}

/// A whole AAC-LC AudioSpecificConfig: object type 2, a defined sampling
/// frequency (by index, or explicit and nonzero), a channel configuration
/// of one to seven, and the plain GASpecificConfig.
fn aac_lc(config: &[u8]) -> Option<()> {
    let mut bits = Bits {
        bytes: config,
        at: 0,
    };
    if bits.take(5)? != 2 {
        return None;
    }
    match bits.take(4)? {
        0..=12 => (),
        15 if bits.take(24)? != 0 => (),
        _ => return None,
    }
    if !(1..=7).contains(&bits.take(4)?) {
        return None;
    }
    // Frame length, then neither a core coder nor an extension.
    bits.take(1)?;
    (bits.take(2)? == 0).then_some(())
}

/// Big-endian bits of `bytes`, read past their end as an error.
struct Bits<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn take(&mut self, count: usize) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..count {
            let byte = self.bytes.get(self.at / 8)?;
            value = (value << 1) | u32::from((byte >> (7 - self.at % 8)) & 1);
            self.at += 1;
        }
        Some(value)
    }
}

/// One MPEG-4 descriptor of `tag` at the front of `bytes`, advancing past it.
fn descriptor<'a>(bytes: &mut &'a [u8], tag: u8) -> Option<&'a [u8]> {
    let (&found, mut rest) = bytes.split_first()?;
    if found != tag {
        return None;
    }
    let mut length = 0usize;
    for _ in 0..4 {
        let (&byte, tail) = rest.split_first()?;
        rest = tail;
        length = (length << 7) | usize::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            let (body, tail) = split(rest, length)?;
            *bytes = tail;
            return Some(body);
        }
    }
    None
}

fn split(bytes: &[u8], at: usize) -> Option<(&[u8], &[u8])> {
    (at <= bytes.len()).then(|| bytes.split_at(at))
}

/// A full box's body after its version and flags.
fn full_body(body: &[u8]) -> Option<&[u8]> {
    body.get(4..)
}

/// The one child box of `kind`; a repeated one is refused.
fn child<'a>(parent: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    let mut found = None;
    for entry in Boxes::new(parent) {
        let (name, body) = entry.ok()?;
        if name == *kind {
            if found.is_some() {
                return None;
            }
            found = Some(body);
        }
    }
    found
}

/// The boxes laid end to end in `bytes`, each length checked; a box whose
/// declared length runs past `bytes` is an error, never a guess.
struct Boxes<'a> {
    rest: &'a [u8],
    failed: bool,
}

impl<'a> Boxes<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            rest: bytes,
            failed: false,
        }
    }
}

impl<'a> Iterator for Boxes<'a> {
    type Item = Result<([u8; 4], &'a [u8]), ()>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() || self.failed {
            return None;
        }
        let parsed = (|| {
            let size = u32::from_be_bytes(self.rest.get(..4)?.try_into().ok()?);
            let kind: [u8; 4] = self.rest.get(4..8)?.try_into().ok()?;
            let (header, size) = match size {
                // Size 0 runs to the end of the file: never whole here.
                0 => return None,
                1 => {
                    let large = self.rest.get(8..16)?.try_into().ok()?;
                    (16, usize::try_from(u64::from_be_bytes(large)).ok()?)
                }
                size => (8, usize::try_from(size).ok()?),
            };
            if size < header {
                return None;
            }
            let (whole, rest) = split(self.rest, size)?;
            Some((kind, &whole[header..], rest))
        })();
        match parsed {
            Some((kind, body, rest)) => {
                self.rest = rest;
                Some(Ok((kind, body)))
            }
            None => {
                self.failed = true;
                Some(Err(()))
            }
        }
    }
}

#[cfg(test)]
mod tests;
