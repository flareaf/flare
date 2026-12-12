//! JPEG marker rewriting for Original attachments (frontend decision 35,
//! wireframe 9.2; docs/guidelines/envelopes.md E2).

use super::StripError;

#[derive(Clone, Copy)]
enum Next {
    Marker,
    Scan,
}

#[derive(Clone, Copy)]
enum Segment {
    Opaque,
    Metadata,
    Sos,
    Dnl,
}

#[derive(Clone, Copy)]
enum State {
    Start,
    StartCode,
    Marker,
    Code(Next),
    LengthHi(Segment),
    LengthLo(Segment, u8),
    ScanComponents(usize),
    Payload { left: usize, zero: bool, next: Next },
    Scan,
    End,
}

pub(super) struct Jpeg {
    state: State,
    saw_scan: bool,
}

impl Jpeg {
    pub(super) fn new() -> Self {
        Self {
            state: State::Start,
            saw_scan: false,
        }
    }

    pub(super) fn feed(&mut self, bytes: &mut [u8]) -> Result<(), StripError> {
        let mut at = 0;
        while at < bytes.len() {
            let byte = bytes[at];
            self.state = match self.state {
                State::Start if byte == 0xff => State::StartCode,
                State::StartCode if byte == 0xd8 => State::Marker,
                State::Marker if byte == 0xff => State::Code(Next::Marker),
                State::Code(from) => self.marker(&mut bytes[at], from)?,
                State::LengthHi(segment) => State::LengthLo(segment, byte),
                State::LengthLo(segment, hi) => segment.payload(u16::from_be_bytes([hi, byte]))?,
                State::ScanComponents(left) if left == 4 + usize::from(byte) * 2 => {
                    self.saw_scan = true;
                    State::Payload {
                        left: left - 1,
                        zero: false,
                        next: Next::Scan,
                    }
                }
                State::Payload { left, zero, next } => {
                    let count = left.min(bytes.len() - at);
                    if zero {
                        bytes[at..at + count].fill(0);
                    }
                    at += count;
                    self.state = if count == left {
                        next.state()
                    } else {
                        State::Payload {
                            left: left - count,
                            zero,
                            next,
                        }
                    };
                    continue;
                }
                State::Scan => {
                    // FF00 is a data byte and RSTn does not end a scan. Other
                    // markers can include metadata between progressive scans.
                    let Some(offset) = bytes[at..].iter().position(|&value| value == 0xff) else {
                        return Ok(());
                    };
                    at += offset + 1;
                    self.state = State::Code(Next::Scan);
                    continue;
                }
                _ => return Err(StripError::Malformed),
            };
            at += 1;
        }
        Ok(())
    }

    fn marker(&self, code: &mut u8, from: Next) -> Result<State, StripError> {
        let in_scan = matches!(from, Next::Scan);
        let segment = match *code {
            0xff => return Ok(State::Code(from)),
            0x00 | 0xd0..=0xd7 if in_scan => return Ok(State::Scan),
            0x01 => return Ok(from.state()), // TEM, no length field
            0xd9 if self.saw_scan => return Ok(State::End),
            0xda => Segment::Sos,
            0xdc if in_scan => Segment::Dnl, // DNL can be followed by entropy data
            0xe1 | 0xed => {
                *code = 0xfe;
                Segment::Metadata
            }
            0xc0..=0xcf | 0xdb..=0xfe => Segment::Opaque,
            _ => return Err(StripError::Malformed),
        };
        Ok(State::LengthHi(segment))
    }

    pub(super) fn finish(self) -> Result<(), StripError> {
        if matches!(self.state, State::End) {
            Ok(())
        } else {
            Err(StripError::Malformed)
        }
    }
}

impl Segment {
    fn payload(self, length: u16) -> Result<State, StripError> {
        let left = usize::from(length.checked_sub(2).ok_or(StripError::Malformed)?);
        let next = match self {
            Self::Sos if matches!(left, 6 | 8 | 10 | 12) => {
                return Ok(State::ScanComponents(left));
            }
            Self::Dnl if left == 2 => Next::Scan,
            Self::Sos | Self::Dnl => return Err(StripError::Malformed),
            _ => Next::Marker,
        };
        Ok(if left == 0 {
            next.state()
        } else {
            State::Payload {
                left,
                zero: matches!(self, Self::Metadata),
                next,
            }
        })
    }
}

impl Next {
    fn state(self) -> State {
        match self {
            Self::Marker => State::Marker,
            Self::Scan => State::Scan,
        }
    }
}
