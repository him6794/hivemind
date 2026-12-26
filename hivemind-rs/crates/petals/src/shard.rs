//! Cuts one GGUF file into parts that stock llama.cpp loads as small models of their own.
//!
//! A layer part holds the tensors of layers `start..end`, renumbered from zero, so a Worker stores and loads
//! only what it computes. It takes hidden states as input embeddings. A part that does not end the model has a
//! one-word vocabulary: its output norm and output matrix are placeholders, and the caller reads the hidden
//! state after its last layer. The part that ends the model keeps the real ones and produces logits.
//!
//! The head part holds the tokenizer and the token embeddings, for the Worker that talks to the client.
//!
//! Only architectures whose layers behave the same after renumbering are accepted, and each was compared with
//! the whole model (`native/layer-engine`). Anything else is refused.

use std::collections::BTreeSet;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;

/// Architectures checked against the unsplit model.
pub const SUPPORTED_ARCHITECTURES: &[&str] = &["llama", "qwen2", "qwen3"];
/// Most header bytes read while looking for its end. The tokenizer makes up nearly all of it.
pub const MAX_HEADER_BYTES: usize = 256 << 20;
const MAX_ENTRIES: u64 = 1 << 20;
const MAX_LAYERS: u32 = 1024;
const MAX_DIMS: u32 = 4;

const UINT32: u32 = 4;
const STRING: u32 = 8;
const ARRAY: u32 = 9;
const F32: u32 = 0;

#[derive(Debug, thiserror::Error)]
pub enum ShardError {
    #[error("file error: {0}")]
    Io(#[from] io::Error),
    /// The bytes given end inside the header. Read more and parse again.
    #[error("the header continues past the bytes that were read")]
    Incomplete,
    #[error("the GGUF header is malformed: {0}")]
    Malformed(&'static str),
    #[error("architecture `{0}` cannot be split across machines")]
    Unsupported(String),
    #[error("layers {start}..{end} are not inside a model of {total}")]
    Range { start: u32, end: u32, total: u32 },
}

/// Which part of a model to cut out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// Tokenizer and token embeddings.
    Head,
    /// Layers `start..end`. The part with the last layer also produces logits.
    Layers { start: u32, end: u32 },
}

#[derive(Debug, Clone)]
struct KeyValue {
    key: String,
    value_type: u32,
    value: Vec<u8>,
}

#[derive(Debug, Clone)]
struct Tensor {
    name: String,
    dims: Vec<u64>,
    kind: u32,
    /// Offset in the whole file.
    offset: u64,
    /// Stored bytes, including the padding up to the next tensor.
    size: u64,
}

/// The header of a GGUF file: everything needed to say which bytes a part needs.
#[derive(Debug, Clone)]
pub struct GgufIndex {
    version: u32,
    alignment: u64,
    key_values: Vec<KeyValue>,
    tensors: Vec<Tensor>,
    header_len: u64,
    architecture: String,
    layers: u32,
    hidden: u32,
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, count: u64) -> Result<&'a [u8], ShardError> {
        let end = usize::try_from(count)
            .ok()
            .and_then(|count| self.at.checked_add(count))
            .filter(|end| *end <= MAX_HEADER_BYTES)
            .ok_or(ShardError::Malformed("the header is too large"))?;
        let taken = self.bytes.get(self.at..end).ok_or(ShardError::Incomplete)?;
        self.at = end;
        Ok(taken)
    }

    fn u32(&mut self) -> Result<u32, ShardError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes(bytes.try_into().expect("four bytes")))
    }

    fn u64(&mut self) -> Result<u64, ShardError> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes(bytes.try_into().expect("eight bytes")))
    }

    fn string(&mut self) -> Result<String, ShardError> {
        let length = self.u64()?;
        String::from_utf8(self.take(length)?.to_vec())
            .map_err(|_| ShardError::Malformed("a name is not UTF-8"))
    }

    fn skip_value(&mut self, value_type: u32) -> Result<(), ShardError> {
        match value_type {
            STRING => {
                let length = self.u64()?;
                self.take(length)?;
            }
            ARRAY => {
                let element = self.u32()?;
                let count = self.u64()?;
                match (scalar_width(element), element) {
                    (Some(width), _) => {
                        let total = count
                            .checked_mul(width)
                            .ok_or(ShardError::Malformed("an array is too large"))?;
                        self.take(total)?;
                    }
                    (None, STRING) => {
                        for _ in 0..count {
                            let length = self.u64()?;
                            self.take(length)?;
                        }
                    }
                    _ => return Err(ShardError::Malformed("an array has an unknown type")),
                }
            }
            other => {
                let width =
                    scalar_width(other).ok_or(ShardError::Malformed("an unknown value type"))?;
                self.take(width)?;
            }
        }
        Ok(())
    }
}

fn scalar_width(value_type: u32) -> Option<u64> {
    match value_type {
        0 | 1 | 7 => Some(1),
        2 | 3 => Some(2),
        4..=6 => Some(4),
        10..=12 => Some(8),
        _ => None,
    }
}

impl GgufIndex {
    /// Parses the header from the first bytes of a file of `file_len` bytes. `Incomplete` means `prefix` is too
    /// short.
    pub fn parse(prefix: &[u8], file_len: u64) -> Result<Self, ShardError> {
        let mut cursor = Cursor {
            bytes: prefix,
            at: 0,
        };
        if cursor.take(4)? != b"GGUF" {
            return Err(ShardError::Malformed("not a GGUF file"));
        }
        let version = cursor.u32()?;
        if !(2..=3).contains(&version) {
            return Err(ShardError::Malformed("unsupported version"));
        }
        let tensor_count = cursor.u64()?;
        let key_count = cursor.u64()?;
        if tensor_count > MAX_ENTRIES || key_count > MAX_ENTRIES {
            return Err(ShardError::Malformed("too many entries"));
        }
        let mut key_values = Vec::new();
        for _ in 0..key_count {
            let key = cursor.string()?;
            let value_type = cursor.u32()?;
            let from = cursor.at;
            cursor.skip_value(value_type)?;
            key_values.push(KeyValue {
                key,
                value_type,
                value: prefix[from..cursor.at].to_vec(),
            });
        }
        let mut tensors = Vec::new();
        for _ in 0..tensor_count {
            let name = cursor.string()?;
            let rank = cursor.u32()?;
            if rank == 0 || rank > MAX_DIMS {
                return Err(ShardError::Malformed("a tensor has an unsupported rank"));
            }
            let dims = (0..rank)
                .map(|_| cursor.u64())
                .collect::<Result<Vec<_>, _>>()?;
            tensors.push(Tensor {
                name,
                dims,
                kind: cursor.u32()?,
                offset: cursor.u64()?,
                size: 0,
            });
        }
        let mut index = Self {
            version,
            alignment: 32,
            key_values,
            tensors,
            header_len: 0,
            architecture: String::new(),
            layers: 0,
            hidden: 0,
        };
        if let Some(alignment) = index.number("general.alignment") {
            if !alignment.is_power_of_two() || alignment > 1 << 16 {
                return Err(ShardError::Malformed("the alignment is not a power of two"));
            }
            index.alignment = u64::from(alignment);
        }
        index.header_len = (cursor.at as u64).next_multiple_of(index.alignment);

        // A tensor ends where the next one starts, so no table of quantization block sizes is needed.
        let mut starts: Vec<u64> = index.tensors.iter().map(|tensor| tensor.offset).collect();
        starts.sort_unstable();
        if starts.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(ShardError::Malformed("two tensors overlap"));
        }
        for tensor in &mut index.tensors {
            if tensor.offset % index.alignment != 0 {
                return Err(ShardError::Malformed("a tensor is not aligned"));
            }
            let start = index
                .header_len
                .checked_add(tensor.offset)
                .ok_or(ShardError::Malformed("a tensor is outside the file"))?;
            let next = starts.partition_point(|offset| *offset <= tensor.offset);
            let end = starts
                .get(next)
                .map_or(Some(file_len), |offset| {
                    index.header_len.checked_add(*offset)
                })
                .filter(|end| *end > start && *end <= file_len)
                .ok_or(ShardError::Malformed("a tensor is outside the file"))?;
            tensor.offset = start;
            tensor.size = end - start;
        }

        let architecture = index
            .key_values
            .iter()
            .find(|entry| entry.key == "general.architecture" && entry.value_type == STRING)
            .and_then(|entry| String::from_utf8(entry.value.get(8..)?.to_vec()).ok())
            .ok_or(ShardError::Malformed("no architecture"))?;
        if !SUPPORTED_ARCHITECTURES.contains(&architecture.as_str()) {
            return Err(ShardError::Unsupported(architecture));
        }
        index.layers = index
            .number(&format!("{architecture}.block_count"))
            .filter(|layers| (1..=MAX_LAYERS).contains(layers))
            .ok_or(ShardError::Malformed("no layer count"))?;
        index.hidden = index
            .number(&format!("{architecture}.embedding_length"))
            .filter(|width| (1..=1 << 20).contains(width))
            .ok_or(ShardError::Malformed("no embedding width"))?;
        index.architecture = architecture;
        let found: BTreeSet<u32> = index
            .tensors
            .iter()
            .filter_map(|tensor| layer_of(&tensor.name).map(|(layer, _)| layer))
            .collect();
        if found.len() != index.layers as usize || found.last() != Some(&(index.layers - 1)) {
            return Err(ShardError::Malformed(
                "the layers do not match the layer count",
            ));
        }
        for required in ["token_embd.weight", "output_norm.weight"] {
            if index.tensor(required).is_none() {
                return Err(ShardError::Malformed(
                    "an embedding or output tensor is missing",
                ));
            }
        }
        Ok(index)
    }

    /// Parses the header of a complete local file.
    pub fn read(file: &mut (impl Read + Seek)) -> Result<Self, ShardError> {
        let file_len = file.seek(SeekFrom::End(0))?;
        let mut want = 1 << 20;
        loop {
            file.seek(SeekFrom::Start(0))?;
            let mut prefix = Vec::new();
            file.by_ref().take(want).read_to_end(&mut prefix)?;
            match Self::parse(&prefix, file_len) {
                Err(ShardError::Incomplete) if want < file_len => want *= 4,
                Err(ShardError::Incomplete) => {
                    return Err(ShardError::Malformed("the file ends inside the header"))
                }
                result => return result,
            }
        }
    }

    pub fn architecture(&self) -> &str {
        &self.architecture
    }

    pub fn layers(&self) -> u32 {
        self.layers
    }

    /// Elements in one hidden state.
    pub fn hidden(&self) -> u32 {
        self.hidden
    }

    /// Bytes from the start of the file to the first tensor.
    pub fn header_len(&self) -> u64 {
        self.header_len
    }

    /// Tensor bytes of `part`. This is close to the memory its weights take.
    pub fn part_bytes(&self, part: Part) -> Result<u64, ShardError> {
        Ok(self.wanted(part)?.iter().map(|(_, t)| t.size).sum())
    }

    /// The byte ranges of the whole file that `write_part` reads, in order and merged. A Worker downloads only
    /// the pieces that cover them.
    pub fn byte_ranges(&self, part: Part) -> Result<Vec<Range<u64>>, ShardError> {
        let mut ranges: Vec<Range<u64>> = self
            .wanted(part)?
            .iter()
            .map(|(_, tensor)| tensor.offset..tensor.offset + tensor.size)
            .collect();
        ranges.push(0..self.header_len);
        ranges.sort_by_key(|range| range.start);
        let mut merged: Vec<Range<u64>> = Vec::new();
        for range in ranges {
            match merged.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => merged.push(range),
            }
        }
        Ok(merged)
    }

    /// Writes `part` as a GGUF file, reading tensors from `source`, which needs only `byte_ranges(part)`.
    pub fn write_part(
        &self,
        part: Part,
        source: &mut (impl Read + Seek),
        out: &mut impl Write,
    ) -> Result<(), ShardError> {
        let wanted = self.wanted(part)?;
        let tail = matches!(part, Part::Layers { end, .. } if end == self.layers);
        let hidden = u64::from(self.hidden);
        // A part in the middle still has to look like a model, with one word in it.
        let ones =
            |count: u64| -> Vec<u8> { (0..count).flat_map(|_| 1f32.to_le_bytes()).collect() };
        let mut placeholders: Vec<(Tensor, Vec<u8>)> = Vec::new();
        if matches!(part, Part::Layers { .. }) && !tail {
            for (name, dims) in [
                ("token_embd.weight", vec![hidden, 1]),
                ("output_norm.weight", vec![hidden]),
            ] {
                let bytes = ones(hidden);
                placeholders.push((
                    Tensor {
                        name: name.into(),
                        dims,
                        kind: F32,
                        offset: 0,
                        size: bytes.len() as u64,
                    },
                    bytes,
                ));
            }
        }
        let key_values = self.part_key_values(part, tail)?;

        let mut header = Vec::new();
        header.extend_from_slice(b"GGUF");
        header.extend_from_slice(&self.version.to_le_bytes());
        header.extend_from_slice(&((placeholders.len() + wanted.len()) as u64).to_le_bytes());
        header.extend_from_slice(&(key_values.len() as u64).to_le_bytes());
        for entry in &key_values {
            put_string(&mut header, &entry.key);
            header.extend_from_slice(&entry.value_type.to_le_bytes());
            header.extend_from_slice(&entry.value);
        }
        let mut offset = 0u64;
        let described = placeholders
            .iter()
            .map(|(tensor, _)| (tensor.name.clone(), tensor))
            .chain(wanted.iter().map(|(name, tensor)| (name.clone(), *tensor)));
        for (name, tensor) in described {
            put_string(&mut header, &name);
            header.extend_from_slice(&(tensor.dims.len() as u32).to_le_bytes());
            for dim in &tensor.dims {
                header.extend_from_slice(&dim.to_le_bytes());
            }
            header.extend_from_slice(&tensor.kind.to_le_bytes());
            header.extend_from_slice(&offset.to_le_bytes());
            offset += tensor.size.next_multiple_of(self.alignment);
        }
        out.write_all(&header)?;
        self.pad(out, header.len() as u64)?;
        for (tensor, bytes) in &placeholders {
            out.write_all(bytes)?;
            self.pad(out, tensor.size)?;
        }
        for (_, tensor) in &wanted {
            source.seek(SeekFrom::Start(tensor.offset))?;
            if io::copy(&mut source.by_ref().take(tensor.size), out)? != tensor.size {
                return Err(ShardError::Malformed("the source ends inside a tensor"));
            }
            self.pad(out, tensor.size)?;
        }
        Ok(())
    }

    fn pad(&self, out: &mut impl Write, written: u64) -> io::Result<()> {
        let padding = written.next_multiple_of(self.alignment) - written;
        out.write_all(&vec![0; padding as usize])
    }

    fn tensor(&self, name: &str) -> Option<&Tensor> {
        self.tensors.iter().find(|tensor| tensor.name == name)
    }

    fn number(&self, key: &str) -> Option<u32> {
        let entry = self.key_values.iter().find(|entry| entry.key == key)?;
        match entry.value_type {
            UINT32 | 5 => {
                let value = u32::from_le_bytes(entry.value.as_slice().try_into().ok()?);
                (entry.value_type == UINT32 || value <= i32::MAX as u32).then_some(value)
            }
            10 | 11 => {
                u32::try_from(u64::from_le_bytes(entry.value.as_slice().try_into().ok()?)).ok()
            }
            _ => None,
        }
    }

    /// The tensors of `part` with the names they get in it.
    fn wanted(&self, part: Part) -> Result<Vec<(String, &Tensor)>, ShardError> {
        let embedding = self.tensor("token_embd.weight").expect("checked by parse");
        let Part::Layers { start, end } = part else {
            return Ok(vec![(embedding.name.clone(), embedding)]);
        };
        if start >= end || end > self.layers {
            return Err(ShardError::Range {
                start,
                end,
                total: self.layers,
            });
        }
        let tail = end == self.layers;
        let mut wanted = Vec::new();
        if tail {
            // The model multiplies by its output matrix and never looks a word up, so that matrix takes the
            // place of the embeddings. llama.cpp then uses it for both, as in a model that ties them.
            let output = self.tensor("output.weight").unwrap_or(embedding);
            wanted.push((embedding.name.clone(), output));
        }
        for tensor in &self.tensors {
            match layer_of(&tensor.name) {
                Some((layer, rest)) => {
                    if (start..end).contains(&layer) {
                        wanted.push((format!("blk.{}.{rest}", layer - start), tensor));
                    }
                }
                None if tensor.name.starts_with("token_embd.")
                    || tensor.name == "output.weight" => {}
                None if tensor.name.starts_with("output") => {
                    if tail {
                        wanted.push((tensor.name.clone(), tensor));
                    }
                }
                // Tensors every layer shares, such as rope factors.
                None => wanted.push((tensor.name.clone(), tensor)),
            }
        }
        Ok(wanted)
    }

    fn part_key_values(&self, part: Part, tail: bool) -> Result<Vec<KeyValue>, ShardError> {
        let Part::Layers { start, end } = part else {
            return Ok(self.key_values.clone());
        };
        let prefix = format!("{}.", self.architecture);
        let mut kept = Vec::new();
        for entry in &self.key_values {
            let mut entry = entry.clone();
            if entry.key.starts_with("tokenizer.") && !tail {
                continue;
            }
            if entry.key == format!("{prefix}block_count") {
                entry.value_type = UINT32;
                entry.value = (end - start).to_le_bytes().to_vec();
            } else if entry.key == format!("{prefix}vocab_size") && !tail {
                continue;
            } else if entry.key.starts_with(&prefix) && entry.value_type == ARRAY {
                self.slice_per_layer(&mut entry, start, end)?;
            }
            kept.push(entry);
        }
        if !tail {
            let mut model = Vec::new();
            put_string(&mut model, "no_vocab");
            kept.push(KeyValue {
                key: "tokenizer.ggml.model".into(),
                value_type: STRING,
                value: model,
            });
            kept.push(KeyValue {
                key: format!("{prefix}vocab_size"),
                value_type: UINT32,
                value: 1u32.to_le_bytes().to_vec(),
            });
        }
        Ok(kept)
    }

    /// Keeps the entries of layers `start..end` in an array with one entry per layer.
    fn slice_per_layer(
        &self,
        entry: &mut KeyValue,
        start: u32,
        end: u32,
    ) -> Result<(), ShardError> {
        let mut cursor = Cursor {
            bytes: &entry.value,
            at: 0,
        };
        let element = cursor.u32()?;
        let count = cursor.u64()?;
        if count != u64::from(self.layers) {
            return Ok(());
        }
        let width = scalar_width(element)
            .ok_or(ShardError::Malformed("a per-layer array holds strings"))?
            as usize;
        let from = 12 + start as usize * width;
        let to = 12 + end as usize * width;
        let mut sliced = element.to_le_bytes().to_vec();
        sliced.extend_from_slice(&u64::from(end - start).to_le_bytes());
        sliced.extend_from_slice(&entry.value[from..to]);
        entry.value = sliced;
        Ok(())
    }
}

fn layer_of(name: &str) -> Option<(u32, &str)> {
    let (layer, rest) = name.strip_prefix("blk.")?.split_once('.')?;
    Some((layer.parse().ok()?, rest))
}

fn put_string(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u64).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

#[cfg(test)]
mod tests;
