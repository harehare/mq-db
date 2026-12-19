//! Byte-level building blocks shared by every stored encoding.
//!
//! All integers are little-endian. Strings are UTF-8 behind a length prefix whose
//! width is part of the name (`str_u16`: a `u16` byte length, `str_u32`: a `u32`).
//! A page link is a `u32` where 0 means "no page" (see [`PageId::link`]).
//!
//! [`PutBytes`] writes these and [`Decoder`] reads them back, so an encoder and its
//! decoder can be read side by side, call for call.

use crate::{error::MqdbError, storage::page::PageId};

fn invalid_data(message: impl Into<String>) -> MqdbError {
    MqdbError::Storage(message.into())
}

/// Narrows a length to the width its field is stored in.
///
/// Callers check sizes first (see `check_block_encodable`), so exceeding the width
/// is a bug and panics rather than silently truncating.
pub(crate) fn len_u8(value: usize, field: &str) -> u8 {
    u8::try_from(value).unwrap_or_else(|_| panic!("{field} exceeds u8 range"))
}

pub(crate) fn len_u16(value: usize, field: &str) -> u16 {
    u16::try_from(value).unwrap_or_else(|_| panic!("{field} exceeds u16 range"))
}

pub(crate) fn len_u32(value: usize, field: &str) -> u32 {
    u32::try_from(value).unwrap_or_else(|_| panic!("{field} exceeds u32 range"))
}

pub(crate) fn usize_from_u32(value: u32, field: &str) -> Result<usize, MqdbError> {
    usize::try_from(value).map_err(|_| invalid_data(format!("{field} exceeds usize range")))
}

/// Writes fixed-width values and length-prefixed strings onto a byte buffer.
pub(crate) trait PutBytes {
    fn put_u8(&mut self, value: u8);
    fn put_u16(&mut self, value: u16);
    fn put_u32(&mut self, value: u32);
    fn put_u64(&mut self, value: u64);
    fn put_i64(&mut self, value: i64);
    fn put_f64(&mut self, value: f64);
    /// `0` or `1`.
    fn put_bool(&mut self, value: bool);
    /// A count or length stored as `u8`; `field` names it if it overflows.
    fn put_len_u8(&mut self, len: usize, field: &str);
    fn put_len_u16(&mut self, len: usize, field: &str);
    fn put_len_u32(&mut self, len: usize, field: &str);
    /// `len u8 | utf-8 bytes`
    fn put_str_u8(&mut self, text: &str, field: &str);
    /// `len u16 | utf-8 bytes`
    fn put_str_u16(&mut self, text: &str, field: &str);
    /// `len u32 | utf-8 bytes`
    fn put_str_u32(&mut self, text: &str, field: &str);
    /// A page that must exist: `page u32`.
    fn put_page(&mut self, page: PageId);
    /// An optional page: `page u32`, 0 for `None`.
    fn put_page_link(&mut self, page: Option<PageId>);
}

impl PutBytes for Vec<u8> {
    fn put_u8(&mut self, value: u8) {
        self.push(value);
    }

    fn put_u16(&mut self, value: u16) {
        self.extend_from_slice(&value.to_le_bytes());
    }

    fn put_u32(&mut self, value: u32) {
        self.extend_from_slice(&value.to_le_bytes());
    }

    fn put_u64(&mut self, value: u64) {
        self.extend_from_slice(&value.to_le_bytes());
    }

    fn put_i64(&mut self, value: i64) {
        self.extend_from_slice(&value.to_le_bytes());
    }

    fn put_f64(&mut self, value: f64) {
        self.extend_from_slice(&value.to_le_bytes());
    }

    fn put_bool(&mut self, value: bool) {
        self.push(u8::from(value));
    }

    fn put_len_u8(&mut self, len: usize, field: &str) {
        self.push(len_u8(len, field));
    }

    fn put_len_u16(&mut self, len: usize, field: &str) {
        self.put_u16(len_u16(len, field));
    }

    fn put_len_u32(&mut self, len: usize, field: &str) {
        self.put_u32(len_u32(len, field));
    }

    fn put_str_u8(&mut self, text: &str, field: &str) {
        self.put_len_u8(text.len(), field);
        self.extend_from_slice(text.as_bytes());
    }

    fn put_str_u16(&mut self, text: &str, field: &str) {
        self.put_len_u16(text.len(), field);
        self.extend_from_slice(text.as_bytes());
    }

    fn put_str_u32(&mut self, text: &str, field: &str) {
        self.put_len_u32(text.len(), field);
        self.extend_from_slice(text.as_bytes());
    }

    fn put_page(&mut self, page: PageId) {
        self.put_u32(page.get());
    }

    fn put_page_link(&mut self, page: Option<PageId>) {
        self.put_u32(PageId::raw_link(page));
    }
}

/// Reads what [`PutBytes`] wrote, failing instead of panicking on short or
/// malformed input.
pub(crate) struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Bytes consumed so far.
    pub(crate) fn position(&self) -> usize {
        self.pos
    }

    pub(crate) fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    pub(crate) fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], MqdbError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| invalid_data("byte offset overflow"))?;
        if end > self.data.len() {
            return Err(invalid_data("unexpected end of stored data"));
        }
        let bytes = &self.data[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], MqdbError> {
        let bytes = self.read_bytes(N)?;
        Ok(bytes.try_into().expect("read_bytes returned N bytes"))
    }

    pub(crate) fn read_u8(&mut self) -> Result<u8, MqdbError> {
        Ok(self.read_array::<1>()?[0])
    }

    pub(crate) fn read_u16(&mut self) -> Result<u16, MqdbError> {
        Ok(u16::from_le_bytes(self.read_array()?))
    }

    pub(crate) fn read_u32(&mut self) -> Result<u32, MqdbError> {
        Ok(u32::from_le_bytes(self.read_array()?))
    }

    pub(crate) fn read_u64(&mut self) -> Result<u64, MqdbError> {
        Ok(u64::from_le_bytes(self.read_array()?))
    }

    pub(crate) fn read_i64(&mut self) -> Result<i64, MqdbError> {
        Ok(i64::from_le_bytes(self.read_array()?))
    }

    pub(crate) fn read_f64(&mut self) -> Result<f64, MqdbError> {
        Ok(f64::from_le_bytes(self.read_array()?))
    }

    pub(crate) fn read_page(&mut self) -> Result<PageId, MqdbError> {
        Ok(PageId::new(self.read_u32()?))
    }

    pub(crate) fn read_page_link(&mut self) -> Result<Option<PageId>, MqdbError> {
        Ok(PageId::link(self.read_u32()?))
    }

    /// A `u32` count as a `usize`.
    pub(crate) fn read_count_u32(&mut self, field: &str) -> Result<usize, MqdbError> {
        usize_from_u32(self.read_u32()?, field)
    }

    fn utf8(bytes: &[u8]) -> Result<String, MqdbError> {
        String::from_utf8(bytes.to_vec())
            .map_err(|e| invalid_data(format!("invalid UTF-8 string: {e}")))
    }

    pub(crate) fn read_str_u8(&mut self) -> Result<String, MqdbError> {
        let len = usize::from(self.read_u8()?);
        Self::utf8(self.read_bytes(len)?)
    }

    pub(crate) fn read_str_u16(&mut self) -> Result<String, MqdbError> {
        let len = usize::from(self.read_u16()?);
        Self::utf8(self.read_bytes(len)?)
    }

    pub(crate) fn read_str_u32(&mut self) -> Result<String, MqdbError> {
        let len = self.read_count_u32("string length")?;
        Self::utf8(self.read_bytes(len)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_put_is_read_back() {
        let mut out = Vec::new();
        out.put_u8(7);
        out.put_u16(513);
        out.put_u32(70_000);
        out.put_u64(u64::MAX - 1);
        out.put_i64(-5);
        out.put_f64(1.5);
        out.put_bool(true);
        out.put_str_u16("héllo", "greeting");
        out.put_str_u32("world", "name");
        out.put_page(PageId::new(9));
        out.put_page_link(None);
        out.put_page_link(Some(PageId::new(4)));

        let mut d = Decoder::new(&out);
        assert_eq!(d.read_u8().unwrap(), 7);
        assert_eq!(d.read_u16().unwrap(), 513);
        assert_eq!(d.read_u32().unwrap(), 70_000);
        assert_eq!(d.read_u64().unwrap(), u64::MAX - 1);
        assert_eq!(d.read_i64().unwrap(), -5);
        assert_eq!(d.read_f64().unwrap(), 1.5);
        assert_eq!(d.read_u8().unwrap(), 1);
        assert_eq!(d.read_str_u16().unwrap(), "héllo");
        assert_eq!(d.read_str_u32().unwrap(), "world");
        assert_eq!(d.read_page().unwrap(), PageId::new(9));
        assert_eq!(d.read_page_link().unwrap(), None);
        assert_eq!(d.read_page_link().unwrap(), Some(PageId::new(4)));
        assert!(d.is_empty());
    }

    #[test]
    fn integers_are_little_endian() {
        let mut out = Vec::new();
        out.put_u32(1);
        out.put_u16(0x0203);
        assert_eq!(out, [1, 0, 0, 0, 3, 2]);
    }

    #[test]
    fn reading_past_the_end_is_an_error() {
        let mut d = Decoder::new(&[1, 2, 3]);
        assert!(d.read_u32().is_err());
        let mut d = Decoder::new(&[5, 0, b'a']);
        assert!(d.read_str_u16().is_err());
    }

    #[test]
    fn a_string_that_is_not_utf8_is_an_error() {
        let mut d = Decoder::new(&[1, 0, 0xFF]);
        assert!(d.read_str_u16().is_err());
    }

    #[test]
    #[should_panic(expected = "count exceeds u16 range")]
    fn a_length_wider_than_its_field_panics() {
        Vec::new().put_len_u16(70_000, "count");
    }
}
