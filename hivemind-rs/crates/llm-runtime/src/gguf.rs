//! Reads the metadata at the head of a GGUF file: the architecture numbers that size the
//! KV cache, the context window, and the file type that names the quantization.
//!
//! Only the key-value section is read. Tensor data is never touched, and arrays (the
//! tokenizer's vocabulary, for example) are skipped by their declared size rather than
//! loaded. Every length is checked against the file before anything is allocated, so a
//! hostile header cannot make the reader allocate more than a small, fixed amount.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

/// The type every model's KV cache is stored as, for keys and values alike. It is passed to llama-server as
/// `--cache-type-k` and `--cache-type-v`, and the planner sizes the cache for it.
pub const KV_CACHE_TYPE: &str = "q8_0";
/// llama.cpp's q8_0 blocks hold 32 values and one f16 scale: 34 bytes for every 32 values.
const Q8_0_BLOCK_VALUES: u64 = 32;
const Q8_0_BLOCK_BYTES: u64 = 34;
/// Largest key the reader accepts, in bytes.
const MAX_KEY_BYTES: u64 = 512;
/// Largest string value the reader keeps, in bytes.
const MAX_STRING_VALUE_BYTES: u64 = 1024;
/// Most key-value entries a header may declare.
const MAX_KV_COUNT: u64 = 1 << 20;
/// Most bytes a header may span, counting the arrays it skips.
pub const MAX_HEADER_BYTES: u64 = 256 << 20;

/// What the reader found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GgufSummary {
    pub version: u32,
    pub architecture: String,
    /// `general.file_type`: the llama.cpp quantization enum value, when the header states it.
    pub file_type: Option<u32>,
    /// `<architecture>.context_length`, when the header states it.
    pub context_length: Option<u32>,
    /// Transformer blocks (layers).
    pub layers: u32,
    /// Sum over all layers of the key/value heads each layer keeps.
    pub kv_heads_total: u64,
    /// Width of one key head, in elements.
    pub key_head_dim: u64,
    /// Width of one value head, in elements.
    pub value_head_dim: u64,
}

impl GgufSummary {
    /// Bytes the KV cache needs for one token across all layers, stored as `KV_CACHE_TYPE`. Each head's keys and
    /// values are rounded up to whole q8_0 blocks, which only matters for head widths that are not a multiple of 32.
    #[must_use]
    pub fn kv_bytes_per_token(&self) -> u64 {
        let blocks_per_head = self
            .key_head_dim
            .div_ceil(Q8_0_BLOCK_VALUES)
            .saturating_add(self.value_head_dim.div_ceil(Q8_0_BLOCK_VALUES));
        self.kv_heads_total
            .saturating_mul(blocks_per_head)
            .saturating_mul(Q8_0_BLOCK_BYTES)
    }
}

/// Reasons a header is refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum GgufError {
    #[error("file error: {0}")]
    Io(String),
    #[error("the file is not a GGUF file")]
    BadMagic,
    #[error("GGUF version {0} is not supported")]
    UnsupportedVersion(u32),
    #[error("the header is malformed: {0}")]
    Malformed(&'static str),
    #[error("the header is larger than the reader accepts")]
    TooLarge,
    #[error("the header does not state {0}, so the KV cache cannot be sized")]
    Missing(&'static str),
}

impl From<std::io::Error> for GgufError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

/// Reads the summary of the GGUF file at `path`.
pub fn read_summary(path: &Path) -> Result<GgufSummary, GgufError> {
    let file = File::open(path)?;
    parse_summary(BufReader::new(file))
}

/// Reads the summary from any seekable reader positioned at the start of a GGUF file.
pub fn parse_summary<R: Read + Seek>(reader: R) -> Result<GgufSummary, GgufError> {
    let mut parser = Parser::new(reader)?;
    let mut magic = [0u8; 4];
    parser.read_exact(&mut magic)?;
    if &magic != b"GGUF" {
        return Err(GgufError::BadMagic);
    }
    let version = parser.u32()?;
    if !(2..=3).contains(&version) {
        return Err(GgufError::UnsupportedVersion(version));
    }
    let _tensor_count = parser.u64()?;
    let kv_count = parser.u64()?;
    if kv_count > MAX_KV_COUNT {
        return Err(GgufError::Malformed("too many key-value entries"));
    }

    let mut found = Found::default();
    for _ in 0..kv_count {
        let key = parser.string(MAX_KEY_BYTES)?;
        let value_type = parser.u32()?;
        match key.as_str() {
            "general.architecture" => {
                found.architecture = Some(parser.string_value(value_type)?);
            }
            "general.file_type" => {
                found.file_type = Some(parser.numeric_u32(value_type)?);
            }
            _ => found.record(&key, value_type, &mut parser)?,
        }
    }

    let architecture = found
        .architecture
        .ok_or(GgufError::Missing("general.architecture"))?;
    let number = |suffix: &str| {
        found
            .numbers
            .get(&format!("{architecture}.{suffix}"))
            .copied()
    };
    let layers = number("block_count").ok_or(GgufError::Missing("block_count"))?;
    let head_count =
        number("attention.head_count").ok_or(GgufError::Missing("attention.head_count"))?;
    let embedding = number("embedding_length").ok_or(GgufError::Missing("embedding_length"))?;
    if head_count == 0 {
        return Err(GgufError::Malformed("attention.head_count is zero"));
    }
    let default_head_dim = u64::from(embedding) / u64::from(head_count);
    let key_head_dim = number("attention.key_length").map_or(default_head_dim, u64::from);
    let value_head_dim = number("attention.value_length").map_or(default_head_dim, u64::from);

    // head_count_kv is either one number for every layer, or one number per layer. Either way the
    // KV cache keeps that many heads per layer, so the summary keeps their sum over all layers.
    let kv_heads_total = match found.kv_heads {
        KvHeads::Scalar(value) => u64::from(value).saturating_mul(u64::from(layers)),
        KvHeads::PerLayer(total) => total,
        KvHeads::Unstated => u64::from(head_count).saturating_mul(u64::from(layers)),
    };
    if layers == 0 || kv_heads_total == 0 {
        return Err(GgufError::Malformed("the layer or head counts are zero"));
    }
    Ok(GgufSummary {
        version,
        architecture: architecture.clone(),
        file_type: found.file_type,
        context_length: number("context_length"),
        layers,
        kv_heads_total,
        key_head_dim,
        value_head_dim,
    })
}

/// The quantization label a GGUF `general.file_type` value names, for the types this reader knows.
/// An unknown value returns `None`, and the caller does not compare it.
#[must_use]
pub fn file_type_label(file_type: u32) -> Option<&'static str> {
    Some(match file_type {
        0 => "F32",
        1 => "F16",
        2 => "Q4_0",
        3 => "Q4_1",
        7 => "Q8_0",
        8 => "Q5_0",
        9 => "Q5_1",
        10 => "Q2_K",
        11 => "Q3_K_S",
        12 => "Q3_K_M",
        13 => "Q3_K_L",
        14 => "Q4_K_S",
        15 => "Q4_K_M",
        16 => "Q5_K_S",
        17 => "Q5_K_M",
        18 => "Q6_K",
        32 => "BF16",
        _ => return None,
    })
}

#[derive(Default)]
struct Found {
    architecture: Option<String>,
    file_type: Option<u32>,
    numbers: HashMap<String, u32>,
    kv_heads: KvHeads,
}

#[derive(Default, Clone, Copy)]
enum KvHeads {
    #[default]
    Unstated,
    Scalar(u32),
    PerLayer(u64),
}

/// Keys the summary needs. Everything else is skipped by its declared size.
const WANTED_SUFFIXES: &[&str] = &[
    ".block_count",
    ".attention.head_count",
    ".attention.head_count_kv",
    ".embedding_length",
    ".attention.key_length",
    ".attention.value_length",
    ".context_length",
];

impl Found {
    fn record<R: Read + Seek>(
        &mut self,
        key: &str,
        value_type: u32,
        parser: &mut Parser<R>,
    ) -> Result<(), GgufError> {
        if !WANTED_SUFFIXES.iter().any(|suffix| key.ends_with(suffix)) {
            return parser.skip_value(value_type, 0);
        }
        if key.ends_with(".attention.head_count_kv") {
            self.kv_heads = if value_type == ARRAY {
                let (element_type, count) = parser.array_header()?;
                let mut total = 0u64;
                for _ in 0..count {
                    total = total.saturating_add(u64::from(parser.numeric_u32(element_type)?));
                }
                KvHeads::PerLayer(total)
            } else {
                KvHeads::Scalar(parser.numeric_u32(value_type)?)
            };
            return Ok(());
        }
        let value = parser.numeric_u32(value_type)?;
        self.numbers.insert(key.to_owned(), value);
        Ok(())
    }
}

const UINT8: u32 = 0;
const INT8: u32 = 1;
const UINT16: u32 = 2;
const INT16: u32 = 3;
const UINT32: u32 = 4;
const INT32: u32 = 5;
const FLOAT32: u32 = 6;
const BOOL: u32 = 7;
const STRING: u32 = 8;
const ARRAY: u32 = 9;
const UINT64: u32 = 10;
const INT64: u32 = 11;
const FLOAT64: u32 = 12;

/// Byte width of a fixed-size scalar type, or `None` for strings and arrays.
fn scalar_width(value_type: u32) -> Option<u64> {
    match value_type {
        UINT8 | INT8 | BOOL => Some(1),
        UINT16 | INT16 => Some(2),
        UINT32 | INT32 | FLOAT32 => Some(4),
        UINT64 | INT64 | FLOAT64 => Some(8),
        _ => None,
    }
}

struct Parser<R> {
    reader: R,
    length: u64,
    consumed: u64,
}

impl<R: Read + Seek> Parser<R> {
    fn new(mut reader: R) -> Result<Self, GgufError> {
        let length = reader.seek(SeekFrom::End(0))?;
        reader.seek(SeekFrom::Start(0))?;
        Ok(Self {
            reader,
            length,
            consumed: 0,
        })
    }

    fn read_exact(&mut self, buffer: &mut [u8]) -> Result<(), GgufError> {
        self.consumed = self.consumed.saturating_add(buffer.len() as u64);
        if self.consumed > MAX_HEADER_BYTES {
            return Err(GgufError::TooLarge);
        }
        self.reader.read_exact(buffer).map_err(|error| {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                GgufError::Malformed("the file ends inside the header")
            } else {
                GgufError::from(error)
            }
        })
    }

    fn u32(&mut self) -> Result<u32, GgufError> {
        let mut bytes = [0u8; 4];
        self.read_exact(&mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, GgufError> {
        let mut bytes = [0u8; 8];
        self.read_exact(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    /// Reads a string whose length must not exceed `limit`.
    fn string(&mut self, limit: u64) -> Result<String, GgufError> {
        let length = self.u64()?;
        if length > limit {
            return Err(GgufError::Malformed(
                "a key or string is longer than the reader accepts",
            ));
        }
        let mut bytes = vec![0u8; length as usize];
        self.read_exact(&mut bytes)?;
        String::from_utf8(bytes).map_err(|_| GgufError::Malformed("a key or string is not UTF-8"))
    }

    /// Reads a string-typed value, or fails when the value has another type.
    fn string_value(&mut self, value_type: u32) -> Result<String, GgufError> {
        if value_type != STRING {
            return Err(GgufError::Malformed("general.architecture is not a string"));
        }
        self.string(MAX_STRING_VALUE_BYTES)
    }

    /// Reads a non-negative integer value as a `u32`. Floats, strings, negative values, and values
    /// above `u32::MAX` are refused, because no count or dimension in a model header is any of them.
    fn numeric_u32(&mut self, value_type: u32) -> Result<u32, GgufError> {
        let width = scalar_width(value_type).ok_or(GgufError::Malformed(
            "a numeric key holds a non-numeric value",
        ))?;
        let mut bytes = [0u8; 8];
        self.read_exact(&mut bytes[..width as usize])?;
        let value: u64 = match value_type {
            UINT8 | BOOL => u64::from(bytes[0]),
            UINT16 => u64::from(u16::from_le_bytes([bytes[0], bytes[1]])),
            UINT32 => u64::from(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
            UINT64 => u64::from_le_bytes(bytes),
            INT8 | INT16 | INT32 | INT64 => {
                let signed = match value_type {
                    INT8 => i64::from(bytes[0] as i8),
                    INT16 => i64::from(i16::from_le_bytes([bytes[0], bytes[1]])),
                    INT32 => {
                        i64::from(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                    }
                    _ => i64::from_le_bytes(bytes),
                };
                u64::try_from(signed)
                    .map_err(|_| GgufError::Malformed("a numeric key is negative"))?
            }
            _ => return Err(GgufError::Malformed("a numeric key is not an integer")),
        };
        u32::try_from(value).map_err(|_| GgufError::Malformed("a numeric key is too large"))
    }

    /// Reads an array header: the element type and the element count.
    fn array_header(&mut self) -> Result<(u32, u64), GgufError> {
        let element_type = self.u32()?;
        let count = self.u64()?;
        Ok((element_type, count))
    }

    /// Moves past one value of `value_type`. `depth` stops nested arrays from recursing without limit.
    fn skip_value(&mut self, value_type: u32, depth: u32) -> Result<(), GgufError> {
        if depth > 2 {
            return Err(GgufError::Malformed("arrays are nested too deeply"));
        }
        match value_type {
            STRING => {
                let length = self.u64()?;
                self.skip_bytes(length)
            }
            ARRAY => {
                let (element_type, count) = self.array_header()?;
                match scalar_width(element_type) {
                    Some(width) => {
                        let total = count
                            .checked_mul(width)
                            .ok_or(GgufError::Malformed("an array is too large"))?;
                        self.skip_bytes(total)
                    }
                    None => {
                        for _ in 0..count {
                            self.skip_value(element_type, depth + 1)?;
                        }
                        Ok(())
                    }
                }
            }
            other => match scalar_width(other) {
                Some(width) => self.skip_bytes(width),
                None => Err(GgufError::Malformed("an unknown value type")),
            },
        }
    }

    /// Moves forward `count` bytes, refusing any move past the end of the file.
    fn skip_bytes(&mut self, count: u64) -> Result<(), GgufError> {
        self.consumed = self.consumed.saturating_add(count);
        if self.consumed > MAX_HEADER_BYTES {
            return Err(GgufError::TooLarge);
        }
        let position = self.reader.stream_position()?;
        let end = position
            .checked_add(count)
            .ok_or(GgufError::Malformed("the file ends inside the header"))?;
        if end > self.length {
            return Err(GgufError::Malformed("the file ends inside the header"));
        }
        self.reader.seek(SeekFrom::Start(end))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Builds a GGUF v3 header from (key, encoded value) pairs.
    fn header(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut bytes = b"GGUF".to_vec();
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(&(entries.len() as u64).to_le_bytes());
        for (key, value) in entries {
            bytes.extend_from_slice(&(key.len() as u64).to_le_bytes());
            bytes.extend_from_slice(key.as_bytes());
            bytes.extend_from_slice(value);
        }
        bytes
    }

    fn string_value(text: &str) -> Vec<u8> {
        let mut bytes = STRING.to_le_bytes().to_vec();
        bytes.extend_from_slice(&(text.len() as u64).to_le_bytes());
        bytes.extend_from_slice(text.as_bytes());
        bytes
    }

    fn u32_value(number: u32) -> Vec<u8> {
        let mut bytes = UINT32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&number.to_le_bytes());
        bytes
    }

    fn string_array(items: &[&str]) -> Vec<u8> {
        let mut bytes = ARRAY.to_le_bytes().to_vec();
        bytes.extend_from_slice(&STRING.to_le_bytes());
        bytes.extend_from_slice(&(items.len() as u64).to_le_bytes());
        for item in items {
            bytes.extend_from_slice(&(item.len() as u64).to_le_bytes());
            bytes.extend_from_slice(item.as_bytes());
        }
        bytes
    }

    fn u32_array(items: &[u32]) -> Vec<u8> {
        let mut bytes = ARRAY.to_le_bytes().to_vec();
        bytes.extend_from_slice(&UINT32.to_le_bytes());
        bytes.extend_from_slice(&(items.len() as u64).to_le_bytes());
        for item in items {
            bytes.extend_from_slice(&item.to_le_bytes());
        }
        bytes
    }

    fn llama_like(kv_heads: Vec<u8>) -> Vec<u8> {
        header(&[
            ("general.architecture", string_value("llama")),
            ("general.file_type", u32_value(7)),
            ("llama.context_length", u32_value(8192)),
            ("llama.block_count", u32_value(32)),
            ("llama.attention.head_count", u32_value(32)),
            ("llama.attention.head_count_kv", kv_heads),
            ("llama.embedding_length", u32_value(4096)),
            (
                "tokenizer.ggml.tokens",
                string_array(&["<s>", "hello", "world"]),
            ),
        ])
    }

    #[test]
    fn a_llama_style_header_gives_the_kv_cache_size_per_token() {
        let summary = parse_summary(Cursor::new(llama_like(u32_value(8)))).expect("parses");
        assert_eq!(summary.architecture, "llama");
        assert_eq!(summary.file_type, Some(7));
        assert_eq!(summary.context_length, Some(8192));
        assert_eq!(summary.layers, 32);
        assert_eq!(summary.key_head_dim, 128);
        // 32 layers x 8 kv heads x (4 + 4 blocks of 32 values) x 34 bytes per q8_0 block.
        assert_eq!(summary.kv_bytes_per_token(), 69_632);
    }

    #[test]
    fn a_head_width_that_is_not_a_multiple_of_32_rounds_up_to_whole_blocks() {
        let summary = GgufSummary {
            version: 3,
            architecture: "llama".to_owned(),
            file_type: None,
            context_length: None,
            layers: 1,
            kv_heads_total: 1,
            key_head_dim: 80,
            value_head_dim: 64,
        };
        // (3 + 2) blocks x 34 bytes.
        assert_eq!(summary.kv_bytes_per_token(), 170);
    }

    #[test]
    fn a_per_layer_kv_head_array_is_summed() {
        let bytes = header(&[
            ("general.architecture", string_value("llama")),
            ("llama.block_count", u32_value(2)),
            ("llama.attention.head_count", u32_value(8)),
            ("llama.attention.head_count_kv", u32_array(&[4, 8])),
            ("llama.embedding_length", u32_value(64)),
        ]);
        let summary = parse_summary(Cursor::new(bytes)).expect("parses");
        assert_eq!(summary.kv_heads_total, 12);
        assert_eq!(summary.key_head_dim, 8);
    }

    #[test]
    fn a_missing_kv_head_count_falls_back_to_the_query_heads() {
        let bytes = header(&[
            ("general.architecture", string_value("llama")),
            ("llama.block_count", u32_value(4)),
            ("llama.attention.head_count", u32_value(8)),
            ("llama.embedding_length", u32_value(512)),
        ]);
        let summary = parse_summary(Cursor::new(bytes)).expect("parses");
        assert_eq!(summary.kv_heads_total, 32);
    }

    #[test]
    fn a_header_without_the_block_count_cannot_size_the_cache() {
        let bytes = header(&[
            ("general.architecture", string_value("llama")),
            ("llama.attention.head_count", u32_value(8)),
            ("llama.embedding_length", u32_value(512)),
        ]);
        assert_eq!(
            parse_summary(Cursor::new(bytes)),
            Err(GgufError::Missing("block_count"))
        );
    }

    #[test]
    fn files_that_are_not_gguf_are_refused() {
        assert_eq!(
            parse_summary(Cursor::new(b"NOPE\x03\0\0\0".to_vec())),
            Err(GgufError::BadMagic)
        );
        let mut bytes = b"GGUF".to_vec();
        bytes.extend_from_slice(&9u32.to_le_bytes());
        assert_eq!(
            parse_summary(Cursor::new(bytes)),
            Err(GgufError::UnsupportedVersion(9))
        );
    }

    #[test]
    fn a_truncated_header_is_refused_without_panicking() {
        let full = llama_like(u32_value(8));
        for cut in [5usize, 20, 60, full.len() - 10] {
            let result = parse_summary(Cursor::new(full[..cut].to_vec()));
            assert!(result.is_err(), "cut at {cut} must fail");
        }
    }

    #[test]
    fn an_array_longer_than_the_file_is_refused() {
        let mut array = ARRAY.to_le_bytes().to_vec();
        array.extend_from_slice(&UINT8.to_le_bytes());
        array.extend_from_slice(&(1u64 << 40).to_le_bytes());
        let bytes = header(&[
            ("general.architecture", string_value("llama")),
            ("tokenizer.ggml.scores", array),
        ]);
        assert!(parse_summary(Cursor::new(bytes)).is_err());
    }

    #[test]
    fn a_negative_dimension_is_refused() {
        let mut negative = INT32.to_le_bytes().to_vec();
        negative.extend_from_slice(&(-8i32).to_le_bytes());
        let bytes = header(&[
            ("general.architecture", string_value("llama")),
            ("llama.block_count", negative),
            ("llama.attention.head_count", u32_value(8)),
            ("llama.embedding_length", u32_value(512)),
        ]);
        assert!(matches!(
            parse_summary(Cursor::new(bytes)),
            Err(GgufError::Malformed(_))
        ));
    }

    #[test]
    fn known_file_types_name_their_quantization() {
        assert_eq!(file_type_label(7), Some("Q8_0"));
        assert_eq!(file_type_label(15), Some("Q4_K_M"));
        assert_eq!(file_type_label(32), Some("BF16"));
        assert_eq!(file_type_label(999), None);
    }
}
