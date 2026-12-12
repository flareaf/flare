//! PNG text/Exif rewriting and checksums (frontend decision 35, wireframe
//! 9.2; docs/guidelines/envelopes.md E2).

use super::{Chunk, StripError};

const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const REPLACEMENT: &[u8; 4] = b"flRm";

#[derive(Clone, Copy)]
enum Order {
    Ihdr,
    BeforeData,
    InData,
    AfterData,
}

enum State {
    Signature,
    Header,
    Data(Data),
    Crc(Crc),
    End,
}

pub(super) struct Png {
    state: State,
    order: Order,
}

impl Png {
    pub(super) fn new() -> Self {
        Self {
            state: State::Signature,
            order: Order::Ihdr,
        }
    }

    pub(super) fn feed(&mut self, chunk: &mut Chunk<'_>) -> Result<(), StripError> {
        while chunk.remaining() > 0 {
            match &mut self.state {
                State::Signature => {
                    let Some(signature) = chunk.header() else {
                        break;
                    };
                    if *signature != *SIGNATURE {
                        return Err(StripError::Malformed);
                    }
                    self.state = State::Header;
                }
                State::Header => {
                    let Some(header) = chunk.header() else {
                        break;
                    };
                    self.state = self.start_chunk(header)?;
                }
                State::Data(data) => {
                    let bytes = chunk.take(data.left as usize);
                    data.left -= bytes.len() as u32;
                    if let Some(crc) = &mut data.rewritten {
                        for byte in bytes {
                            data.original = crc_byte(data.original, *byte);
                            *crc = crc_byte(*crc, 0);
                            *byte = 0;
                        }
                    } else {
                        data.original = crc_update(data.original, bytes);
                    }
                    if data.left == 0 {
                        self.state = data.crc();
                    }
                }
                State::Crc(crc) => {
                    crc.transfer(chunk)?;
                    if crc.checked == 4 {
                        self.state = if crc.ends { State::End } else { State::Header };
                    }
                }
                State::End => return Err(StripError::Malformed),
            }
        }
        Ok(())
    }

    fn start_chunk(&mut self, header: &mut [u8; 8]) -> Result<State, StripError> {
        let [a, b, c, d, t0, t1, t2, t3] = *header;
        let length = u32::from_be_bytes([a, b, c, d]);
        let kind = [t0, t1, t2, t3];
        if length > 0x7fff_ffff
            || !kind.iter().all(u8::is_ascii_alphabetic)
            || !t2.is_ascii_uppercase()
        {
            return Err(StripError::Malformed);
        }
        self.order = match (self.order, &kind) {
            (Order::Ihdr, b"IHDR") if length == 13 => Order::BeforeData,
            (Order::Ihdr, _) | (_, b"IHDR") => return Err(StripError::Malformed),
            (Order::BeforeData | Order::InData, b"IDAT") => Order::InData,
            (Order::InData | Order::AfterData, b"IEND") if length == 0 => Order::AfterData,
            (_, b"IDAT" | b"IEND") => return Err(StripError::Malformed),
            (Order::InData, _) => Order::AfterData,
            (order, _) => order,
        };
        let rewritten = if matches!(&kind, b"eXIf" | b"tEXt" | b"zTXt" | b"iTXt") {
            header[4..].copy_from_slice(REPLACEMENT);
            Some(crc_update(u32::MAX, REPLACEMENT))
        } else {
            None
        };
        let data = Data {
            left: length,
            original: crc_update(u32::MAX, &kind),
            rewritten,
            ends: &kind == b"IEND",
        };
        Ok(if length == 0 {
            data.crc()
        } else {
            State::Data(data)
        })
    }

    pub(super) fn finish(self) -> Result<(), StripError> {
        if matches!(self.state, State::End) {
            Ok(())
        } else {
            Err(StripError::Malformed)
        }
    }
}

struct Data {
    left: u32,
    original: u32,
    rewritten: Option<u32>,
    ends: bool,
}

impl Data {
    fn crc(&self) -> State {
        State::Crc(Crc {
            original: (!self.original).to_be_bytes(),
            rewritten: self.rewritten.map(|crc| (!crc).to_be_bytes()),
            checked: 0,
            ends: self.ends,
        })
    }
}

struct Crc {
    original: [u8; 4],
    rewritten: Option<[u8; 4]>,
    checked: usize,
    ends: bool,
}

impl Crc {
    fn transfer(&mut self, chunk: &mut Chunk<'_>) -> Result<(), StripError> {
        let bytes = chunk.take(4 - self.checked);
        let end = self.checked + bytes.len();
        if *bytes != self.original[self.checked..end] {
            return Err(StripError::Malformed);
        }
        if let Some(rewritten) = self.rewritten {
            bytes.copy_from_slice(&rewritten[self.checked..end]);
        }
        self.checked = end;
        Ok(())
    }
}

const CRC_TABLE: [u32; 256] = crc_table();

const fn crc_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut index = 0;
    while index < table.len() {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ if crc & 1 == 0 { 0 } else { 0xedb8_8320 };
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
}

fn crc_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc = crc_byte(crc, byte);
    }
    crc
}

fn crc_byte(crc: u32, byte: u8) -> u32 {
    (crc >> 8) ^ CRC_TABLE[usize::from(crc as u8 ^ byte)]
}
