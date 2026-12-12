//! Length-preserving metadata stripping (frontend decision 35, wireframe
//! 9.2, ARCHITECTURE.md §1; docs/guidelines/envelopes.md E2).

mod jpeg;
mod mp4;
mod png;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Jpeg,
    Png,
    Mp4,
    None,
}

impl Format {
    pub fn for_type(media_type: &str) -> Self {
        match media_type {
            "image/jpeg" => Self::Jpeg,
            "image/png" => Self::Png,
            "video/mp4" | "video/quicktime" => Self::Mp4,
            _ => Self::None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StripError {
    Malformed,
    Write,
}

enum State {
    Jpeg(jpeg::Jpeg),
    Png(png::Png),
    Mp4(mp4::Mp4),
    Pass,
    Failed(StripError),
}

/// A streaming rewriter. A successful stream emits exactly as many bytes as
/// it takes in, in the same order, with no retained payload.
pub struct Stripper {
    state: State,
    carry: Carry,
}

impl Stripper {
    pub fn new(format: Format) -> Self {
        let state = match format {
            Format::Jpeg => State::Jpeg(jpeg::Jpeg::new()),
            Format::Png => State::Png(png::Png::new()),
            Format::Mp4 => State::Mp4(mp4::Mp4::new()),
            Format::None => State::Pass,
        };
        Self {
            state,
            carry: Carry::default(),
        }
    }

    /// Emit rewritten bytes to the sealer. A split header is held until its
    /// type is known; the rest is rewritten in place. An error invalidates the
    /// stream, including any prefix that the sink already received.
    pub fn feed(
        &mut self,
        bytes: &mut [u8],
        mut emit: impl FnMut(&[u8]) -> Result<(), StripError>,
    ) -> Result<(), StripError> {
        let result = match &mut self.state {
            State::Jpeg(jpeg) => jpeg
                .feed(bytes)
                .and_then(|()| emit_nonempty(bytes, &mut emit)),
            State::Png(png) => {
                let mut chunk = Chunk::new(bytes, &mut self.carry);
                png.feed(&mut chunk).and_then(|()| chunk.emit(&mut emit))
            }
            State::Mp4(mp4) => {
                let mut chunk = Chunk::new(bytes, &mut self.carry);
                mp4.feed(&mut chunk).and_then(|()| chunk.emit(&mut emit))
            }
            State::Pass => emit_nonempty(bytes, &mut emit),
            State::Failed(error) => return Err(*error),
        };
        if let Err(error) = result {
            self.carry.len = 0;
            self.state = State::Failed(error);
        }
        result
    }

    pub fn finish(self) -> Result<(), StripError> {
        if self.carry.len != 0 {
            return Err(StripError::Malformed);
        }
        match self.state {
            State::Jpeg(jpeg) => jpeg.finish(),
            State::Png(png) => png.finish(),
            State::Mp4(mp4) => mp4.finish(),
            State::Pass => Ok(()),
            State::Failed(error) => Err(error),
        }
    }
}

fn emit_nonempty(
    bytes: &[u8],
    emit: &mut impl FnMut(&[u8]) -> Result<(), StripError>,
) -> Result<(), StripError> {
    if bytes.is_empty() {
        Ok(())
    } else {
        emit(bytes)
    }
}

#[derive(Default)]
struct Carry {
    bytes: [u8; 8],
    len: usize,
}

/// A chunk has at most two output slices: the completed header held back
/// from the last call, and the processed run of this call's original buffer.
struct Chunk<'a> {
    bytes: &'a mut [u8],
    carry: &'a mut Carry,
    prefix: [u8; 8],
    prefix_len: usize,
    head: usize,
    tail: usize,
    at: usize,
}

impl<'a> Chunk<'a> {
    fn new(bytes: &'a mut [u8], carry: &'a mut Carry) -> Self {
        let tail = bytes.len();
        Self {
            bytes,
            carry,
            prefix: [0; 8],
            prefix_len: 0,
            head: 0,
            tail,
            at: 0,
        }
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.at
    }

    fn take(&mut self, limit: usize) -> &mut [u8] {
        let start = self.at;
        self.at += limit.min(self.remaining());
        &mut self.bytes[start..self.at]
    }

    fn header(&mut self) -> Option<&mut [u8; 8]> {
        let start = self.at;
        let held = self.carry.len;
        if held == 0 && self.remaining() >= 8 {
            self.at += 8;
            return self.bytes[start..self.at].first_chunk_mut();
        }

        let count = (8 - held).min(self.remaining());
        self.at += count;
        self.carry.bytes[held..held + count].copy_from_slice(&self.bytes[start..self.at]);
        if held + count < 8 {
            self.carry.len = held + count;
            self.tail = start;
            return None;
        }

        self.carry.len = 0;
        self.head = self.at;
        self.prefix_len = 8;
        self.prefix = self.carry.bytes;
        Some(&mut self.prefix)
    }

    fn emit(
        self,
        emit: &mut impl FnMut(&[u8]) -> Result<(), StripError>,
    ) -> Result<(), StripError> {
        emit_nonempty(&self.prefix[..self.prefix_len], emit)?;
        emit_nonempty(&self.bytes[self.head..self.tail], emit)
    }
}
