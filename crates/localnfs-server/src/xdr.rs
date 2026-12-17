use bytes::{Buf, BufMut, BytesMut};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum XdrError {
    #[error("unexpected EOF while decoding XDR")]
    UnexpectedEof,
    #[error("invalid UTF-8 string in XDR")]
    InvalidUtf8,
    #[error("opaque length {0} exceeds limit")]
    LengthTooLarge(usize),
}

pub type XdrResult<T> = Result<T, XdrError>;

const MAX_OPAQUE_LEN: usize = crate::rpc::MAX_RECORD;

#[derive(Clone)]
pub struct XdrReader<'a> {
    buf: &'a [u8],
}

impl<'a> XdrReader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    pub fn remaining(&self) -> usize {
        self.buf.len()
    }

    pub fn read_u32(&mut self) -> XdrResult<u32> {
        if self.buf.len() < 4 {
            return Err(XdrError::UnexpectedEof);
        }
        Ok(self.buf.get_u32())
    }

    pub fn read_i32(&mut self) -> XdrResult<i32> {
        if self.buf.len() < 4 {
            return Err(XdrError::UnexpectedEof);
        }
        Ok(self.buf.get_i32())
    }

    pub fn read_u64(&mut self) -> XdrResult<u64> {
        if self.buf.len() < 8 {
            return Err(XdrError::UnexpectedEof);
        }
        Ok(self.buf.get_u64())
    }

    pub fn read_i64(&mut self) -> XdrResult<i64> {
        if self.buf.len() < 8 {
            return Err(XdrError::UnexpectedEof);
        }
        Ok(self.buf.get_i64())
    }

    pub fn read_bool(&mut self) -> XdrResult<bool> {
        Ok(self.read_u32()? != 0)
    }

    pub fn read_fixed_opaque(&mut self, len: usize) -> XdrResult<&'a [u8]> {
        let padded = len.checked_add(3).ok_or(XdrError::LengthTooLarge(len))? & !3;
        if self.buf.len() < padded {
            return Err(XdrError::UnexpectedEof);
        }
        let data = &self.buf[..len];
        self.buf = &self.buf[padded..];
        Ok(data)
    }

    pub fn read_opaque(&mut self) -> XdrResult<&'a [u8]> {
        let len = self.read_u32()? as usize;
        if len > MAX_OPAQUE_LEN {
            return Err(XdrError::LengthTooLarge(len));
        }
        self.read_fixed_opaque(len)
    }

    pub fn read_string(&mut self) -> XdrResult<String> {
        let bytes = self.read_opaque()?;
        std::str::from_utf8(bytes)
            .map(|s| s.to_string())
            .map_err(|_| XdrError::InvalidUtf8)
    }

    pub fn read_bitmap(&mut self) -> XdrResult<Vec<u32>> {
        Ok(self.bitmap_words()?.collect())
    }

    // Consume the whole field before callers inspect the first two
    // NFSv4.0 words. The common GETATTR path needs no temporary Vec.
    pub(crate) fn bitmap_words(&mut self) -> XdrResult<impl Iterator<Item = u32> + 'a> {
        let count = self.read_u32()? as usize;
        if count > 64 {
            return Err(XdrError::LengthTooLarge(count));
        }
        let bytes = self.read_fixed_opaque(count * 4)?;
        Ok(bytes
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_be_bytes))
    }
}

pub struct XdrWriter {
    buf: BytesMut,
}

impl XdrWriter {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(256),
        }
    }

    pub fn into_bytes(self) -> BytesMut {
        self.buf
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    /// Backfill an XDR word reserved by this encoder (never a peer offset).
    pub(crate) fn patch_u32(&mut self, offset: usize, value: u32) {
        self.buf[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        self.buf.truncate(len);
    }

    pub fn write_u32(&mut self, v: u32) {
        self.buf.put_u32(v);
    }

    pub fn write_i32(&mut self, v: i32) {
        self.buf.put_i32(v);
    }

    pub fn write_u64(&mut self, v: u64) {
        self.buf.put_u64(v);
    }

    pub fn write_i64(&mut self, v: i64) {
        self.buf.put_i64(v);
    }

    pub fn write_bool(&mut self, v: bool) {
        self.write_u32(if v { 1 } else { 0 });
    }

    pub fn write_fixed_opaque(&mut self, data: &[u8]) {
        self.buf.put_slice(data);
        let rem = data.len() % 4;
        if rem != 0 {
            let pad = 4 - rem;
            for _ in 0..pad {
                self.buf.put_u8(0);
            }
        }
    }

    pub fn write_opaque(&mut self, data: &[u8]) {
        self.write_u32(data.len() as u32);
        self.write_fixed_opaque(data);
    }

    pub fn write_string(&mut self, s: &str) {
        self.write_opaque(s.as_bytes());
    }

    pub fn write_bitmap(&mut self, words: &[u32]) {
        // Trim trailing zero words per RFC 7530
        let mut len = words.len();
        while len > 0 && words[len - 1] == 0 {
            len -= 1;
        }
        self.write_u32(len as u32);
        for &w in &words[..len] {
            self.write_u32(w);
        }
    }
}

impl Default for XdrWriter {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
pub fn pad4(len: usize) -> usize {
    (len + 3) & !3
}
