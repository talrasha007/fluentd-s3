// Narrow binding to the public z_stream ABI on 64-bit Linux and macOS.
use std::{
    ffi::{c_char, c_int, c_uint, c_ulong, c_void},
    io::{self, Read, Write},
    mem::size_of,
};

use crate::invalid;

#[repr(C)]
struct Stream {
    next_in: *const u8,
    avail_in: c_uint,
    total_in: c_ulong,
    next_out: *mut u8,
    avail_out: c_uint,
    total_out: c_ulong,
    msg: *const c_char,
    state: *mut c_void,
    zalloc: Option<unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> *mut c_void>,
    zfree: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    opaque: *mut c_void,
    data_type: c_int,
    adler: c_ulong,
    reserved: c_ulong,
}

#[link(name = "z")]
unsafe extern "C" {
    fn zlibVersion() -> *const c_char;
    fn deflateInit2_(
        s: &mut Stream,
        level: c_int,
        method: c_int,
        bits: c_int,
        mem: c_int,
        strategy: c_int,
        version: *const c_char,
        size: c_int,
    ) -> c_int;
    fn inflateInit2_(s: &mut Stream, bits: c_int, version: *const c_char, size: c_int) -> c_int;
    fn deflate(s: &mut Stream, flush: c_int) -> c_int;
    fn inflate(s: &mut Stream, flush: c_int) -> c_int;
    fn deflateEnd(s: &mut Stream) -> c_int;
    fn inflateEnd(s: &mut Stream) -> c_int;
}

const GZIP_BITS: i32 = 15 + 16;
const SYNC: i32 = 2;
const FINISH: i32 = 4;
const END: i32 = 1;
const BUF_ERROR: i32 = -5;

// zlib keeps a pointer to the stream, so the allocation must never move.
struct Codec {
    stream: Box<Stream>,
    encode: bool,
    buffer: Box<[u8]>,
}

// The stream owns its zlib state and every call requires exclusive access.
unsafe impl Send for Codec {}

impl Codec {
    fn new(level: Option<u8>) -> io::Result<Self> {
        // Zero selects the default allocator. zlib checks version and ABI size.
        let mut s: Box<Stream> = Box::new(unsafe { std::mem::zeroed() });
        let size = size_of::<Stream>() as c_int;
        let status = unsafe {
            match level {
                Some(n) => deflateInit2_(&mut s, n.into(), 8, GZIP_BITS, 8, 0, zlibVersion(), size),
                None => inflateInit2_(&mut s, GZIP_BITS, zlibVersion(), size),
            }
        };
        if status != 0 {
            return Err(io::Error::other("zlib initialization failed"));
        }
        Ok(Self {
            stream: s,
            encode: level.is_some(),
            buffer: vec![0; 32768].into_boxed_slice(),
        })
    }

    fn process(&mut self, data: &[u8], flush: i32, out: &mut impl Write) -> io::Result<bool> {
        let s = &mut *self.stream;
        s.next_in = data.as_ptr();
        s.avail_in = data
            .len()
            .try_into()
            .map_err(|_| invalid("zlib input too large"))?;
        loop {
            s.next_out = self.buffer.as_mut_ptr();
            s.avail_out = self.buffer.len() as u32;
            // Both slices remain alive for this call and their lengths fit uInt.
            let code = unsafe {
                if self.encode {
                    deflate(s, flush)
                } else {
                    inflate(s, flush)
                }
            };
            if !matches!(code, 0 | END | BUF_ERROR) || (code == BUF_ERROR && s.avail_in != 0) {
                return Err(invalid(format!("zlib error {code}")));
            }
            let written = self.buffer.len() - s.avail_out as usize;
            if written != 0 {
                out.write_all(&self.buffer[..written])?;
            }
            if code == END {
                return Ok(true);
            }
            if s.avail_in == 0 && s.avail_out != 0 {
                return Ok(false);
            }
        }
    }
}

impl Drop for Codec {
    fn drop(&mut self) {
        // Exactly one matching End call for every successful Init.
        unsafe {
            if self.encode {
                deflateEnd(&mut self.stream);
            } else {
                inflateEnd(&mut self.stream);
            }
        }
    }
}

pub struct Encoder<W> {
    codec: Codec,
    out: W,
}

impl<W: Write> Encoder<W> {
    pub fn new(out: W, level: u8) -> io::Result<Self> {
        Ok(Self {
            codec: Codec::new(Some(level))?,
            out,
        })
    }

    pub fn size(&self) -> u64 {
        self.codec.stream.total_out
    }

    pub fn finish(mut self) -> io::Result<W> {
        if !self.codec.process(&[], FINISH, &mut self.out)? {
            return Err(invalid("unfinished gzip"));
        }
        self.out.flush()?;
        Ok(self.out)
    }
}

impl<W: Write> Write for Encoder<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.codec.process(buf, 0, &mut self.out)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.codec.process(&[], SYNC, &mut self.out)?;
        self.out.flush()
    }
}

// PackedForward may contain concatenated members. Only local crash recovery
// accepts EOF before the trailer. CRC failures are always reported.
pub fn decode(mut input: impl Read, mut output: impl Write, recover: bool) -> io::Result<()> {
    let mut buf = [0; 32768];
    let mut codec = Codec::new(None)?;
    let mut ended = false;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            return if ended || recover {
                Ok(())
            } else {
                Err(invalid("truncated gzip"))
            };
        }
        let mut chunk = &buf[..n];
        while !chunk.is_empty() {
            if ended {
                codec = Codec::new(None)?;
            }
            ended = codec.process(chunk, 0, &mut output)?;
            chunk = &chunk[chunk.len() - codec.stream.avail_in as usize..];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concatenated_members_and_crash() -> io::Result<()> {
        let mut enc = Encoder::new(Vec::new(), 1)?;
        let text = b"abc\n".repeat(50000);
        enc.write_all(&text)?;
        enc.flush()?;
        let cut = enc.size() as usize;
        let data = enc.finish()?;
        let mut raw = Vec::new();
        decode(&data[..cut], &mut raw, true)?;
        assert_eq!(raw, text);
        assert!(decode(&data[..cut], io::sink(), false).is_err());
        raw.clear();
        decode(&data.repeat(2)[..], &mut raw, false)?;
        assert_eq!(raw, text.repeat(2));
        Ok(())
    }
}
