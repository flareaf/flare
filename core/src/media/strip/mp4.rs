//! MP4/QuickTime box rewriting (frontend decision 35, wireframe 9.2;
//! docs/guidelines/envelopes.md E2). Preserve media and its absolute offsets.

use super::{Chunk, StripError};

#[derive(Clone, Copy)]
enum Kind {
    Container,
    Metadata,
    Media,
    Uuid,
    Opaque,
}

#[derive(Clone, Copy)]
enum State {
    Header,
    Large(Kind),
    Payload { left: u64, zero: bool },
    MediaToEnd,
}

pub(super) struct Mp4 {
    state: State,
    position: u64,
    // Only moov/trak are walked. Their normal nesting is moov → trak.
    ends: [u64; 2],
    depth: usize,
}

impl Mp4 {
    pub(super) fn new() -> Self {
        Self {
            state: State::Header,
            position: 0,
            ends: [0; 2],
            depth: 0,
        }
    }

    pub(super) fn feed(&mut self, chunk: &mut Chunk<'_>) -> Result<(), StripError> {
        while chunk.remaining() > 0 {
            match self.state {
                State::Header => {
                    self.close_containers();
                    self.require_header()?;
                    let Some(header) = chunk.header() else {
                        break;
                    };
                    self.basic_header(header)?;
                }
                State::Large(kind) => {
                    self.require_header()?;
                    let Some(header) = chunk.header() else {
                        break;
                    };
                    self.advance_header()?;
                    self.start_box(kind, u64::from_be_bytes(*header), 16)?;
                }
                State::Payload { left, zero } => {
                    let count = left.min(chunk.remaining() as u64);
                    let bytes = chunk.take(count as usize);
                    if zero {
                        bytes.fill(0);
                    }
                    self.position += count;
                    self.state = if count == left {
                        State::Header
                    } else {
                        State::Payload {
                            left: left - count,
                            zero,
                        }
                    };
                }
                State::MediaToEnd => {
                    chunk.take(chunk.remaining());
                    break;
                }
            }
        }
        Ok(())
    }

    fn require_header(&self) -> Result<(), StripError> {
        if self.depth > 0 && self.ends[self.depth - 1] - self.position < 8 {
            Err(StripError::Malformed)
        } else {
            Ok(())
        }
    }

    fn advance_header(&mut self) -> Result<(), StripError> {
        self.position = self.position.checked_add(8).ok_or(StripError::Malformed)?;
        Ok(())
    }

    fn basic_header(&mut self, header: &mut [u8; 8]) -> Result<(), StripError> {
        let [a, b, c, d, t0, t1, t2, t3] = *header;
        let kind = match &[t0, t1, t2, t3] {
            b"moov" | b"trak" => Kind::Container,
            b"udta" | b"meta" => {
                header[4..].copy_from_slice(b"free");
                Kind::Metadata
            }
            b"mdat" => Kind::Media,
            b"uuid" => Kind::Uuid,
            _ => Kind::Opaque,
        };
        self.advance_header()?;
        match u32::from_be_bytes([a, b, c, d]) {
            0 => {
                if self.depth != 0 || !matches!(kind, Kind::Media) {
                    return Err(StripError::Malformed);
                }
                self.state = State::MediaToEnd;
                Ok(())
            }
            1 => {
                self.state = State::Large(kind);
                Ok(())
            }
            size => self.start_box(kind, u64::from(size), 8),
        }
    }

    fn start_box(&mut self, kind: Kind, size: u64, header: u64) -> Result<(), StripError> {
        let left = size.checked_sub(header).ok_or(StripError::Malformed)?;
        if matches!(kind, Kind::Uuid) && left < 16 {
            return Err(StripError::Malformed);
        }
        let end = self
            .position
            .checked_add(left)
            .ok_or(StripError::Malformed)?;
        if self.depth > 0 && end > self.ends[self.depth - 1] {
            return Err(StripError::Malformed);
        }
        self.state = match kind {
            Kind::Container if left > 0 => {
                let parent = self.ends.get_mut(self.depth).ok_or(StripError::Malformed)?;
                *parent = end;
                self.depth += 1;
                State::Header
            }
            _ if left == 0 => State::Header,
            _ => State::Payload {
                left,
                zero: matches!(kind, Kind::Metadata),
            },
        };
        Ok(())
    }

    fn close_containers(&mut self) {
        while self.depth > 0 && self.ends[self.depth - 1] == self.position {
            self.depth -= 1;
        }
    }

    pub(super) fn finish(mut self) -> Result<(), StripError> {
        self.close_containers();
        if self.position > 0
            && self.depth == 0
            && matches!(self.state, State::Header | State::MediaToEnd)
        {
            Ok(())
        } else {
            Err(StripError::Malformed)
        }
    }
}
