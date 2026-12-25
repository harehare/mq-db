//! Byte-level building blocks shared by every stored encoding.
//!
//! All integers are little-endian. Strings are UTF-8 behind a length prefix whose
//! width is part of the name (`str_u16`: a `u16` byte length, `str_u32`: a `u32`).
//! A page link is a `u32` where 0 means "no page" (see [`PageId::link`]).
//!
//! [`PutBytes`] writes these and [`Decoder`] reads them back, so an encoder and its
//! decoder can be read side by side, call for call.

use crate::{
    error::MqdbError,
    storage::page::{CatalogDigest, Generation, PageId},
};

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

/// The first 8 bytes of a hash, as a `u64`.
pub(crate) fn leading_u64(hash: &[u8]) -> u64 {
    Decoder::new(hash)
        .read_u64()
        .expect("a hash is at least 8 bytes")
}

/// Writes fixed-width values and length-prefixed strings onto a byte buffer.
pub(crate) trait PutBytes {
    fn put_u8(&mut self, value: u8);
    fn put_u16(&mut self, value: u16);
    fn put_u32(&mut self, value: u32);
    fn put_u64(&mut self, value: u64);
    fn put_i64(&mut self, value: i64);
    fn put_f32(&mut self, value: f32);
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
    /// A format's identifying bytes, written as they are.
    fn put_magic<const N: usize>(&mut self, magic: &[u8; N]);
    /// A page that must exist: `page u32`.
    fn put_page(&mut self, page: PageId);
    /// An optional page: `page u32`, 0 for `None`.
    fn put_page_link(&mut self, page: Option<PageId>);
    /// `generation u64`
    fn put_generation(&mut self, generation: Generation);
    /// `digest u64`
    fn put_digest(&mut self, digest: CatalogDigest);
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

    fn put_f32(&mut self, value: f32) {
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

    fn put_magic<const N: usize>(&mut self, magic: &[u8; N]) {
        self.extend_from_slice(magic);
    }

    fn put_page(&mut self, page: PageId) {
        self.put_u32(page.get());
    }

    fn put_page_link(&mut self, page: Option<PageId>) {
        self.put_u32(PageId::raw_link(page));
    }

    fn put_generation(&mut self, generation: Generation) {
        self.put_u64(generation.get());
    }

    fn put_digest(&mut self, digest: CatalogDigest) {
        self.put_u64(digest.get());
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

    /// Consumes `N` bytes and says whether they are `magic`.
    pub(crate) fn read_magic<const N: usize>(
        &mut self,
        magic: &[u8; N],
    ) -> Result<bool, MqdbError> {
        Ok(&self.read_array::<N>()? == magic)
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

    pub(crate) fn read_f32(&mut self) -> Result<f32, MqdbError> {
        Ok(f32::from_le_bytes(self.read_array()?))
    }

    pub(crate) fn read_f64(&mut self) -> Result<f64, MqdbError> {
        Ok(f64::from_le_bytes(self.read_array()?))
    }

    pub(crate) fn read_page(&mut self) -> Result<PageId, MqdbError> {
        Ok(PageId::new(self.read_u32()?))
    }

    pub(crate) fn read_generation(&mut self) -> Result<Generation, MqdbError> {
        Ok(Generation::new(self.read_u64()?))
    }

    pub(crate) fn read_digest(&mut self) -> Result<CatalogDigest, MqdbError> {
        Ok(CatalogDigest::new(self.read_u64()?))
    }

    pub(crate) fn read_page_link(&mut self) -> Result<Option<PageId>, MqdbError> {
        Ok(PageId::link(self.read_u32()?))
    }

    /// A `u32` count as a `usize`.
    pub(crate) fn read_count_u32(&mut self, field: &str) -> Result<usize, MqdbError> {
        usize_from_u32(self.read_u32()?, field)
    }

    fn utf8(bytes: &[u8]) -> Result<&str, MqdbError> {
        std::str::from_utf8(bytes).map_err(|e| invalid_data(format!("invalid UTF-8 string: {e}")))
    }

    pub(crate) fn read_str_u8(&mut self) -> Result<String, MqdbError> {
        let len = usize::from(self.read_u8()?);
        Self::utf8(self.read_bytes(len)?).map(str::to_string)
    }

    pub(crate) fn read_str_u16(&mut self) -> Result<String, MqdbError> {
        let len = usize::from(self.read_u16()?);
        Self::utf8(self.read_bytes(len)?).map(str::to_string)
    }

    pub(crate) fn read_str_u32(&mut self) -> Result<String, MqdbError> {
        self.read_text_u32().map(str::to_string)
    }

    /// [`read_str_u32`](Self::read_str_u32) without copying the text.
    pub(crate) fn read_text_u32(&mut self) -> Result<&'a str, MqdbError> {
        let len = self.read_count_u32("string length")?;
        Self::utf8(self.read_bytes(len)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_magic_is_written_as_is_and_checked_on_read() {
        let mut out = Vec::new();
        out.put_magic(b"MQXY");
        out.put_u8(7);
        assert_eq!(out, b"MQXY\x07");

        let mut d = Decoder::new(&out);
        assert!(d.read_magic(b"MQXY").unwrap());
        assert_eq!(d.read_u8().unwrap(), 7);

        let mut d = Decoder::new(&out);
        assert!(!d.read_magic(b"MQXZ").unwrap());
        assert!(Decoder::new(b"MQ").read_magic(b"MQXY").is_err());
    }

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

    mod properties {
        use proptest::prelude::*;

        use super::*;

        /// One value in a stream, so a mixed sequence can be written and read back.
        #[derive(Debug, Clone, PartialEq)]
        enum Value {
            U8(u8),
            U16(u16),
            U32(u32),
            U64(u64),
            I64(i64),
            F64(f64),
            Bool(bool),
            Str8(String),
            Str16(String),
            Str32(String),
            Page(u32),
            Link(Option<u32>),
        }

        fn short(max: usize) -> impl Strategy<Value = String> {
            prop::string::string_regex(&format!("\\PC{{0,{max}}}")).expect("valid regex")
        }

        fn arb_value() -> impl Strategy<Value = Value> {
            prop_oneof![
                any::<u8>().prop_map(Value::U8),
                any::<u16>().prop_map(Value::U16),
                any::<u32>().prop_map(Value::U32),
                any::<u64>().prop_map(Value::U64),
                any::<i64>().prop_map(Value::I64),
                any::<f64>()
                    .prop_filter("NaN != NaN", |f| !f.is_nan())
                    .prop_map(Value::F64),
                any::<bool>().prop_map(Value::Bool),
                // The u8 prefix holds 255 bytes, and a char is up to 4.
                short(40).prop_map(Value::Str8),
                short(60).prop_map(Value::Str16),
                short(60).prop_map(Value::Str32),
                any::<u32>().prop_map(Value::Page),
                prop::option::of(1..u32::MAX).prop_map(Value::Link),
            ]
        }

        fn put(out: &mut Vec<u8>, value: &Value) {
            match value {
                Value::U8(v) => out.put_u8(*v),
                Value::U16(v) => out.put_u16(*v),
                Value::U32(v) => out.put_u32(*v),
                Value::U64(v) => out.put_u64(*v),
                Value::I64(v) => out.put_i64(*v),
                Value::F64(v) => out.put_f64(*v),
                Value::Bool(v) => out.put_bool(*v),
                Value::Str8(v) => out.put_str_u8(v, "text"),
                Value::Str16(v) => out.put_str_u16(v, "text"),
                Value::Str32(v) => out.put_str_u32(v, "text"),
                Value::Page(v) => out.put_page(PageId::new(*v)),
                Value::Link(v) => out.put_page_link(v.map(PageId::new)),
            }
        }

        fn read(d: &mut Decoder<'_>, like: &Value) -> Result<Value, MqdbError> {
            Ok(match like {
                Value::U8(_) => Value::U8(d.read_u8()?),
                Value::U16(_) => Value::U16(d.read_u16()?),
                Value::U32(_) => Value::U32(d.read_u32()?),
                Value::U64(_) => Value::U64(d.read_u64()?),
                Value::I64(_) => Value::I64(d.read_i64()?),
                Value::F64(_) => Value::F64(d.read_f64()?),
                Value::Bool(_) => Value::Bool(d.read_u8()? == 1),
                Value::Str8(_) => Value::Str8(d.read_str_u8()?),
                Value::Str16(_) => Value::Str16(d.read_str_u16()?),
                Value::Str32(_) => Value::Str32(d.read_str_u32()?),
                Value::Page(_) => Value::Page(d.read_page()?.get()),
                Value::Link(_) => Value::Link(d.read_page_link()?.map(PageId::get)),
            })
        }

        proptest! {
            /// A stream of any mix of values reads back in order, using every byte.
            #[test]
            fn a_stream_reads_back_what_was_put(values in prop::collection::vec(arb_value(), 0..24)) {
                let mut out = Vec::new();
                for v in &values {
                    put(&mut out, v);
                }
                let mut d = Decoder::new(&out);
                for v in &values {
                    prop_assert_eq!(&read(&mut d, v).unwrap(), v);
                }
                prop_assert!(d.is_empty());
            }

            /// Cutting a stream anywhere short of its end fails cleanly at some value.
            #[test]
            fn a_cut_stream_is_an_error_not_a_panic(
                values in prop::collection::vec(arb_value(), 1..12),
                cut in any::<prop::sample::Index>(),
            ) {
                let mut out = Vec::new();
                for v in &values {
                    put(&mut out, v);
                }
                let at = cut.index(out.len());
                let mut d = Decoder::new(&out[..at]);
                let failed = values.iter().any(|v| read(&mut d, v).is_err());
                prop_assert!(failed || at == out.len());
            }

            #[test]
            fn decoding_arbitrary_bytes_never_panics(data in prop::collection::vec(any::<u8>(), 0..64)) {
                let mut d = Decoder::new(&data);
                let _ = d.read_str_u8();
                let _ = d.read_str_u16();
                let _ = d.read_str_u32();
                let _ = d.read_page_link();
                let _ = d.read_f64();
            }
        }
    }
}
