// MessagePack reader for Fluent Forward v1. Skip unneeded metadata without
// allocating a tree. Bound network input, decompressed data, depth and records.
use std::io::{self, Read, Write};

use crate::{gzip, invalid};

const LIMIT: usize = 16 * 1024 * 1024;
const MAX_RECORDS: usize = 100_000;

#[derive(Default)]
pub struct Batch {
    pub logs: Vec<Vec<u8>>,
    pub chunk: Option<Vec<u8>>,
}

enum Token {
    Array(usize),
    Map(usize),
    Bytes(usize),
    Time,
    Nil,
    Other,
}
use Token::*;

struct Reader<R>(R);

impl<R: Read> Reader<R> {
    fn number(&mut self, n: usize) -> io::Result<usize> {
        let mut b = [0; 4];
        self.0.read_exact(&mut b[4 - n..])?;
        Ok(u32::from_be_bytes(b) as usize)
    }

    fn discard(&mut self, n: usize) -> io::Result<()> {
        if io::copy(&mut self.0.by_ref().take(n as u64), &mut io::sink())? != n as u64 {
            return Err(invalid("truncated MessagePack field"));
        }
        Ok(())
    }

    fn token(&mut self) -> io::Result<Token> {
        let m = self.number(1)? as u8;
        Ok(match m {
            0x00..=0x7f | 0xe0..=0xff => Time,
            0x80..=0x8f => Map((m & 15).into()),
            0x90..=0x9f => Array((m & 15).into()),
            0xa0..=0xbf => Bytes((m & 31).into()),
            0xc0 => Nil,
            0xc1 => return Err(invalid("reserved MessagePack marker")),
            0xc2 | 0xc3 => Other,
            0xc4 | 0xd9 => Bytes(self.number(1)?),
            0xc5 | 0xda => Bytes(self.number(2)?),
            0xc6 | 0xdb => Bytes(self.number(4)?),
            0xdc => Array(self.number(2)?),
            0xdd => Array(self.number(4)?),
            0xde => Map(self.number(2)?),
            0xdf => Map(self.number(4)?),
            0xca | 0xcb => {
                self.discard(4 << (m - 0xca))?;
                Other
            }
            0xcc..=0xd3 => {
                self.discard(1 << (m & 3))?;
                Time
            }
            0xc7..=0xc9 | 0xd4..=0xd8 => {
                let n = if m < 0xd4 {
                    self.number(1 << (m - 0xc7))?
                } else {
                    1 << (m - 0xd4)
                };
                let kind = self.number(1)?;
                self.discard(n)?;
                if n == 8 && kind == 0 { Time } else { Other }
            }
        })
    }

    fn skip(&mut self, token: Token, depth: u8) -> io::Result<()> {
        if depth > 32 {
            return Err(invalid("MessagePack nesting too deep"));
        }
        let n = match token {
            Array(n) => n,
            Map(n) => n * 2,
            Bytes(n) => return self.discard(n),
            _ => return Ok(()),
        };
        for _ in 0..n {
            let field = self.token()?;
            self.skip(field, depth + 1)?;
        }
        Ok(())
    }

    fn bytes(&mut self, n: usize) -> io::Result<Vec<u8>> {
        if n > LIMIT {
            return Err(invalid("MessagePack field too large"));
        }
        let mut b = Vec::new();
        self.0.by_ref().take(n as u64).read_to_end(&mut b)?;
        if b.len() != n {
            return Err(invalid("truncated MessagePack string"));
        }
        Ok(b)
    }

    fn string(&mut self) -> io::Result<Vec<u8>> {
        let Bytes(n) = self.token()? else {
            return Err(invalid("expected string"));
        };
        self.bytes(n)
    }

    fn record(&mut self, batch: &mut Batch) -> io::Result<()> {
        if batch.logs.len() >= MAX_RECORDS {
            return Err(invalid("too many records"));
        }
        let Map(n) = self.token()? else {
            return Err(invalid("expected record"));
        };
        let mut log = None;
        for _ in 0..n {
            if self.string()? == b"log" {
                log = Some(self.string()?);
            } else {
                let value = self.token()?;
                self.skip(value, 0)?;
            }
        }
        batch
            .logs
            .push(log.ok_or_else(|| invalid("missing log field"))?);
        Ok(())
    }

    fn entry(&mut self, batch: &mut Batch) -> io::Result<()> {
        if !matches!(self.token()?, Array(2)) || !matches!(self.token()?, Time) {
            return Err(invalid("expected [time, record]"));
        }
        self.record(batch)
    }

    fn options(&mut self, batch: &mut Batch) -> io::Result<bool> {
        let n = match self.token()? {
            Nil => return Ok(false),
            Map(n) => n,
            _ => return Err(invalid("expected options")),
        };
        let mut gzip = false;
        for _ in 0..n {
            match self.string()?.as_slice() {
                b"chunk" => batch.chunk = Some(self.string()?),
                b"compressed" => match self.string()?.as_slice() {
                    b"gzip" => gzip = true,
                    b"text" => (),
                    _ => return Err(invalid("unsupported compression")),
                },
                _ => {
                    let value = self.token()?;
                    self.skip(value, 0)?;
                }
            }
        }
        Ok(gzip)
    }
}

struct Limited(Vec<u8>);
impl Write for Limited {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.0.len() + buf.len() > LIMIT {
            return Err(invalid("decompressed batch too large"));
        }
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn read(input: impl Read) -> io::Result<Batch> {
    let mut r = Reader(input.take(LIMIT as u64));
    let mut batch = Batch::default();
    let count = match r.token()? {
        Nil => return Ok(batch),
        Array(n @ 2..=4) => n,
        _ => return Err(invalid("expected Forward frame")),
    };
    let Bytes(tag) = r.token()? else {
        return Err(invalid("expected tag"));
    };
    r.discard(tag)?;
    let mut packed = None;
    let fields = match r.token()? {
        Time => {
            r.record(&mut batch)?;
            3
        }
        Array(n) => {
            for _ in 0..n {
                r.entry(&mut batch)?;
            }
            2
        }
        Bytes(n) => {
            packed = Some(r.bytes(n)?);
            2
        }
        _ => return Err(invalid("unsupported Forward mode")),
    };
    if count < fields || count > fields + 1 {
        return Err(invalid("invalid frame length"));
    }
    let compressed = count > fields && r.options(&mut batch)?;
    if let Some(mut data) = packed {
        if compressed {
            let mut raw = Limited(Vec::new());
            gzip::decode(&data[..], &mut raw, false)?;
            data = raw.0;
        }
        let mut stream = Reader(&data[..]);
        while !stream.0.is_empty() {
            stream.entry(&mut batch)?;
        }
    } else if compressed {
        return Err(invalid("gzip requires PackedForward"));
    }
    Ok(batch)
}

pub fn ack(mut out: impl Write, chunk: &[u8]) -> io::Result<()> {
    out.write_all(b"\x81\xa3ack")?;
    match chunk.len() {
        n @ 0..=31 => out.write_all(&[0xa0 | n as u8])?,
        n @ 32..=255 => out.write_all(&[0xd9, n as u8])?,
        n => {
            out.write_all(&[0xdb])?;
            out.write_all(&(n as u32).to_be_bytes())?;
        }
    }
    out.write_all(chunk)
}

#[cfg(test)]
mod tests {
    use super::*;
    const ENTRY: &[u8] = b"\x92\x01\x81\xa3log\xa2ok";

    #[test]
    fn docker_and_forward() -> io::Result<()> {
        let mut input = &b"\x94\xa1x\xce\x00\x00\x01\x02\x82\xa6source\xa3out\xa3log\xc4\x02hi\x81\xa5chunk\xa2id\xc0\x92\xa1y\x92"[..];
        let msg = read(&mut input)?;
        assert_eq!(msg.logs, [b"hi"]);
        let mut response = Vec::new();
        ack(&mut response, &msg.chunk.unwrap())?;
        assert_eq!(response, b"\x81\xa3ack\xa2id");
        assert!(read(&mut input)?.logs.is_empty());
        let evt = b"\x92\xd7\x00\x00\x00\x00\x01\x00\x00\x00\x02\x81\xa3log\xa1x";
        assert_eq!(
            read(&[input, ENTRY, evt].concat()[..])?.logs,
            [b"ok".as_slice(), b"x"]
        );
        Ok(())
    }

    #[test]
    fn packed_modes() -> io::Result<()> {
        let mut plain = vec![0x92, 0xa0, 0xa0 | ENTRY.len() as u8];
        plain.extend(ENTRY);
        assert_eq!(read(&plain[..])?.logs, [b"ok"]);
        let mut enc = gzip::Encoder::new(Vec::new(), 1)?;
        enc.write_all(ENTRY)?;
        let data = enc.finish()?.repeat(2);
        let mut msg = vec![0x93, 0xa0, 0xc4, data.len() as u8];
        msg.extend(data);
        msg.extend(b"\x81\xaacompressed\xa4gzip");
        assert_eq!(read(&msg[..])?.logs, [b"ok", b"ok"]);
        msg[6] ^= 1;
        assert!(read(&msg[..]).is_err());
        assert!(read(&b"\x92\xa0\xc6\xff\xff\xff\xff"[..]).is_err());
        Ok(())
    }
}
