//! Restricted ONNX import for the fixed hcode operators.
//!
//! The importer reads an untrusted `.onnx` file and returns a model description
//! only if every part of it is inside a small, explicit envelope: one default
//! operator domain, a fixed operator allowlist, static float shapes, no subgraphs,
//! functions, external data or custom operators, and bounded node counts and
//! tensor sizes. Anything else is refused with a reason, never ignored. The
//! protobuf reader is local and bounds-checked; it does not recurse.
//!
//! Importing does not execute the model. The description carries what a later
//! stage needs to price and run it: initializer bytes, the node list in
//! dependency order, and resource estimates computed from the inferred shapes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use crate::sha256_digest;

pub const MAX_MODEL_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_NODES: usize = 4096;
pub const MAX_NAME_BYTES: usize = 256;
pub const MAX_RANK: usize = 6;
pub const MAX_TENSOR_BYTES: u64 = 64 * 1024 * 1024;
/// Sum of all node output tensors: an upper bound on the memory intermediates need.
pub const MAX_INTERMEDIATE_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_NODE_IO: usize = 8;
pub const MIN_OPSET: i64 = 13;
pub const MAX_OPSET: i64 = 21;

/// The operators the fixed hcode kernels cover.
pub const ALLOWED_OPS: &[&str] = &[
    "Add",
    "Concat",
    "Exp",
    "Gelu",
    "Gemm",
    "Identity",
    "Log",
    "MatMul",
    "Mul",
    "Relu",
    "Reshape",
    "Softmax",
    "Tanh",
    "Transpose",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnnxImportError {
    TooLarge,
    Malformed(&'static str),
    UnsupportedDomain(String),
    UnsupportedOpset(i64),
    UnsupportedFeature(&'static str),
    UnsupportedOperator(String),
    UnsupportedAttribute { op: String, attribute: String },
    UnsupportedDType(i32),
    DynamicShape(String),
    RankTooLarge(String),
    TensorTooLarge(String),
    ModelTooComplex(&'static str),
    DuplicateName(String),
    UndefinedValue(String),
    ShapeMismatch { node: String, reason: &'static str },
    BadInitializer { name: String, reason: &'static str },
    ResourceLimit(&'static str),
}

impl fmt::Display for OnnxImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(f, "model exceeds {MAX_MODEL_BYTES} bytes"),
            Self::Malformed(why) => write!(f, "malformed ONNX file: {why}"),
            Self::UnsupportedDomain(d) => write!(f, "operator domain {d:?} is not supported"),
            Self::UnsupportedOpset(v) => {
                write!(f, "opset {v} is outside {MIN_OPSET}..={MAX_OPSET}")
            }
            Self::UnsupportedFeature(what) => write!(f, "{what} is not supported"),
            Self::UnsupportedOperator(op) => write!(f, "operator {op} is not in the allowlist"),
            Self::UnsupportedAttribute { op, attribute } => {
                write!(f, "attribute {attribute} of {op} is not supported")
            }
            Self::UnsupportedDType(t) => write!(f, "element type {t} is not supported"),
            Self::DynamicShape(name) => write!(f, "tensor {name} does not have a static shape"),
            Self::RankTooLarge(name) => {
                write!(f, "tensor {name} has more than {MAX_RANK} dimensions")
            }
            Self::TensorTooLarge(name) => {
                write!(f, "tensor {name} is larger than {MAX_TENSOR_BYTES} bytes")
            }
            Self::ModelTooComplex(why) => write!(f, "model is too complex: {why}"),
            Self::DuplicateName(n) => write!(f, "name {n:?} is defined twice"),
            Self::UndefinedValue(n) => write!(f, "value {n:?} is used before it is defined"),
            Self::ShapeMismatch { node, reason } => write!(f, "node {node}: {reason}"),
            Self::BadInitializer { name, reason } => write!(f, "initializer {name}: {reason}"),
            Self::ResourceLimit(what) => write!(f, "{what} exceeds its limit"),
        }
    }
}

impl std::error::Error for OnnxImportError {}

type Result<T> = std::result::Result<T, OnnxImportError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DType {
    Float32,
    Int64,
}

impl DType {
    #[must_use]
    pub fn size(self) -> u64 {
        match self {
            Self::Float32 => 4,
            Self::Int64 => 8,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Attr {
    Int(i64),
    Float(f32),
    Ints(Vec<i64>),
    Str(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelTensor {
    pub name: String,
    pub shape: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Initializer {
    pub name: String,
    pub dtype: DType,
    pub shape: Vec<u64>,
    /// Little-endian element bytes, whichever encoding the file used.
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportedNode {
    pub op: String,
    pub inputs: Vec<String>,
    pub output: String,
    pub output_shape: Vec<u64>,
    pub attributes: BTreeMap<String, Attr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportedModel {
    pub model_sha256: String,
    pub opset: i64,
    pub inputs: Vec<ModelTensor>,
    pub outputs: Vec<ModelTensor>,
    pub initializers: Vec<Initializer>,
    /// Nodes in dependency order.
    pub nodes: Vec<ImportedNode>,
    pub parameter_bytes: u64,
    pub intermediate_bytes: u64,
    /// Multiply-accumulate count of the matrix products, saturating.
    pub estimated_macs: u64,
}

// ---------------------------------------------------------------------------
// Protobuf wire reader. Bounds-checked, non-recursive.
// ---------------------------------------------------------------------------

enum Wire<'a> {
    Varint(u64),
    Fixed64,
    Len(&'a [u8]),
    Fixed32(u32),
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn varint(&mut self) -> Result<u64> {
        let mut value = 0_u64;
        for shift in (0..70).step_by(7) {
            let byte = *self
                .buf
                .get(self.pos)
                .ok_or(OnnxImportError::Malformed("truncated varint"))?;
            self.pos += 1;
            if shift == 63 && byte > 1 {
                return Err(OnnxImportError::Malformed("varint overflow"));
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(OnnxImportError::Malformed("varint is too long"))
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.buf.len())
            .ok_or(OnnxImportError::Malformed("length runs past the end"))?;
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn next(&mut self) -> Result<Option<(u32, Wire<'a>)>> {
        if self.pos == self.buf.len() {
            return Ok(None);
        }
        let tag = self.varint()?;
        let field =
            u32::try_from(tag >> 3).map_err(|_| OnnxImportError::Malformed("field number"))?;
        if field == 0 {
            return Err(OnnxImportError::Malformed("field number zero"));
        }
        let wire = match tag & 7 {
            0 => Wire::Varint(self.varint()?),
            1 => {
                self.take(8)?;
                Wire::Fixed64
            }
            2 => {
                let len = usize::try_from(self.varint()?)
                    .map_err(|_| OnnxImportError::Malformed("length"))?;
                Wire::Len(self.take(len)?)
            }
            5 => Wire::Fixed32(u32::from_le_bytes(
                self.take(4)?.try_into().unwrap_or_default(),
            )),
            _ => return Err(OnnxImportError::Malformed("unsupported wire type")),
        };
        Ok(Some((field, wire)))
    }
}

fn text(bytes: &[u8]) -> Result<String> {
    if bytes.len() > MAX_NAME_BYTES * 16 {
        return Err(OnnxImportError::Malformed("string is too long"));
    }
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| OnnxImportError::Malformed("string is not UTF-8"))
}

fn name(bytes: &[u8]) -> Result<String> {
    if bytes.len() > MAX_NAME_BYTES {
        return Err(OnnxImportError::ModelTooComplex("a name is too long"));
    }
    text(bytes)
}

/// Appends the values of a repeated varint field, packed or not.
fn push_varints(wire: &Wire<'_>, out: &mut Vec<u64>, limit: usize) -> Result<()> {
    match wire {
        Wire::Varint(value) => out.push(*value),
        Wire::Len(bytes) => {
            let mut reader = Reader::new(bytes);
            while reader.pos < bytes.len() {
                out.push(reader.varint()?);
                if out.len() > limit {
                    return Err(OnnxImportError::ModelTooComplex("a list is too long"));
                }
            }
        }
        _ => return Err(OnnxImportError::Malformed("wrong wire type for integers")),
    }
    if out.len() > limit {
        return Err(OnnxImportError::ModelTooComplex("a list is too long"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Parsed (unvalidated) messages
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RawTensor {
    dims: Vec<u64>,
    data_type: i32,
    name: String,
    raw: Option<Vec<u8>>,
    floats: Vec<u8>,
    int64s: Vec<u8>,
    other_typed_data: bool,
    external: bool,
}

#[derive(Default)]
struct RawAttr {
    name: String,
    kind: i32,
    f: Option<f32>,
    i: Option<i64>,
    s: Option<Vec<u8>>,
    ints: Vec<u64>,
    forbidden: Option<&'static str>,
}

#[derive(Default)]
struct RawNode {
    inputs: Vec<String>,
    outputs: Vec<String>,
    op: String,
    domain: String,
    attrs: Vec<RawAttr>,
}

struct RawValueInfo {
    name: String,
    elem_type: i32,
    dims: Vec<Option<u64>>,
}

#[derive(Default)]
struct RawGraph {
    nodes: Vec<RawNode>,
    initializers: Vec<RawTensor>,
    inputs: Vec<RawValueInfo>,
    outputs: Vec<RawValueInfo>,
}

fn parse_tensor(bytes: &[u8]) -> Result<RawTensor> {
    let mut tensor = RawTensor::default();
    let mut reader = Reader::new(bytes);
    let mut dims = Vec::new();
    while let Some((field, wire)) = reader.next()? {
        match (field, wire) {
            (1, wire) => push_varints(&wire, &mut dims, MAX_RANK + 1)?,
            (2, Wire::Varint(v)) => tensor.data_type = i32::try_from(v).unwrap_or(-1),
            (4, Wire::Len(b)) => tensor.floats.extend_from_slice(b),
            (4, Wire::Fixed32(v)) => tensor.floats.extend_from_slice(&v.to_le_bytes()),
            (7, Wire::Len(b)) => {
                // Packed int64: varints, re-encoded as little-endian elements.
                let mut inner = Reader::new(b);
                while inner.pos < b.len() {
                    tensor
                        .int64s
                        .extend_from_slice(&inner.varint()?.to_le_bytes());
                    if tensor.int64s.len() as u64 > MAX_TENSOR_BYTES {
                        return Err(OnnxImportError::TensorTooLarge(String::from("initializer")));
                    }
                }
            }
            (7, Wire::Varint(v)) => tensor.int64s.extend_from_slice(&v.to_le_bytes()),
            (8, Wire::Len(b)) => tensor.name = name(b)?,
            (9, Wire::Len(b)) => tensor.raw = Some(b.to_vec()),
            (13, _) => tensor.external = true,
            (14, Wire::Varint(v)) => {
                if v != 0 {
                    tensor.external = true;
                }
            }
            // int32_data, string_data, double_data, uint64_data and segment: not usable here.
            (3 | 5 | 6 | 10 | 11, _) => tensor.other_typed_data = true,
            _ => {}
        }
    }
    tensor.dims = dims;
    Ok(tensor)
}

fn parse_attr(bytes: &[u8]) -> Result<RawAttr> {
    let mut attr = RawAttr::default();
    let mut reader = Reader::new(bytes);
    while let Some((field, wire)) = reader.next()? {
        match (field, wire) {
            (1, Wire::Len(b)) => attr.name = name(b)?,
            (2, Wire::Fixed32(v)) => attr.f = Some(f32::from_bits(v)),
            (3, Wire::Varint(v)) => attr.i = Some(i64::from_le_bytes(v.to_le_bytes())),
            (4, Wire::Len(b)) => attr.s = Some(b.to_vec()),
            (8, wire) => push_varints(&wire, &mut attr.ints, 64)?,
            (20, Wire::Varint(v)) => attr.kind = i32::try_from(v).unwrap_or(-1),
            (5, _) => attr.forbidden = Some("tensor attributes"),
            (6 | 11, _) => attr.forbidden = Some("subgraph attributes"),
            (7 | 9 | 10 | 14 | 15 | 21 | 22 | 23 | 24, _) => {
                attr.forbidden = Some("this attribute type");
            }
            _ => {}
        }
    }
    Ok(attr)
}

fn parse_node(bytes: &[u8]) -> Result<RawNode> {
    let mut node = RawNode::default();
    let mut reader = Reader::new(bytes);
    while let Some((field, wire)) = reader.next()? {
        match (field, wire) {
            (1, Wire::Len(b)) => {
                node.inputs.push(name(b)?);
                if node.inputs.len() > MAX_NODE_IO {
                    return Err(OnnxImportError::ModelTooComplex(
                        "a node has too many inputs",
                    ));
                }
            }
            (2, Wire::Len(b)) => {
                node.outputs.push(name(b)?);
                if node.outputs.len() > MAX_NODE_IO {
                    return Err(OnnxImportError::ModelTooComplex(
                        "a node has too many outputs",
                    ));
                }
            }
            (4, Wire::Len(b)) => node.op = name(b)?,
            (5, Wire::Len(b)) => {
                node.attrs.push(parse_attr(b)?);
                if node.attrs.len() > 16 {
                    return Err(OnnxImportError::ModelTooComplex(
                        "a node has too many attributes",
                    ));
                }
            }
            (7, Wire::Len(b)) => node.domain = name(b)?,
            _ => {}
        }
    }
    Ok(node)
}

fn parse_value_info(bytes: &[u8]) -> Result<RawValueInfo> {
    let mut info = RawValueInfo {
        name: String::new(),
        elem_type: 0,
        dims: Vec::new(),
    };
    let mut reader = Reader::new(bytes);
    while let Some((field, wire)) = reader.next()? {
        match (field, wire) {
            (1, Wire::Len(b)) => info.name = name(b)?,
            (2, Wire::Len(type_proto)) => {
                let mut types = Reader::new(type_proto);
                while let Some((tfield, twire)) = types.next()? {
                    if let (1, Wire::Len(tensor_type)) = (tfield, twire) {
                        let mut tensor = Reader::new(tensor_type);
                        while let Some((f, w)) = tensor.next()? {
                            match (f, w) {
                                (1, Wire::Varint(v)) => {
                                    info.elem_type = i32::try_from(v).unwrap_or(-1);
                                }
                                (2, Wire::Len(shape)) => {
                                    let mut shape = Reader::new(shape);
                                    while let Some((sf, sw)) = shape.next()? {
                                        if let (1, Wire::Len(dim)) = (sf, sw) {
                                            if info.dims.len() > MAX_RANK {
                                                return Err(OnnxImportError::RankTooLarge(
                                                    info.name.clone(),
                                                ));
                                            }
                                            info.dims.push(parse_dim(dim)?);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    } else if tfield == 4
                        || tfield == 5
                        || tfield == 6
                        || tfield == 8
                        || tfield == 9
                    {
                        // sequence, map, optional, sparse tensor: not tensors.
                        info.elem_type = -2;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(info)
}

/// `Some(n)` for a fixed dimension, `None` for a symbolic or missing one.
fn parse_dim(bytes: &[u8]) -> Result<Option<u64>> {
    let mut reader = Reader::new(bytes);
    let mut value = None;
    while let Some((field, wire)) = reader.next()? {
        if let (1, Wire::Varint(v)) = (field, wire) {
            let v = i64::try_from(v).map_err(|_| OnnxImportError::Malformed("dimension"))?;
            if v < 0 {
                return Err(OnnxImportError::Malformed("negative dimension"));
            }
            value = Some(v.cast_unsigned());
        }
    }
    Ok(value)
}

struct RawModel {
    opsets: Vec<(String, i64)>,
    graph: RawGraph,
    has_functions: bool,
}

fn parse_model(bytes: &[u8]) -> Result<RawModel> {
    let mut model = RawModel {
        opsets: Vec::new(),
        graph: RawGraph::default(),
        has_functions: false,
    };
    let mut saw_graph = false;
    let mut reader = Reader::new(bytes);
    while let Some((field, wire)) = reader.next()? {
        match (field, wire) {
            (8, Wire::Len(b)) => {
                let mut domain = String::new();
                let mut version = 0_i64;
                let mut inner = Reader::new(b);
                while let Some((f, w)) = inner.next()? {
                    match (f, w) {
                        (1, Wire::Len(d)) => domain = name(d)?,
                        (2, Wire::Varint(v)) => version = v.cast_signed(),
                        _ => {}
                    }
                }
                model.opsets.push((domain, version));
                if model.opsets.len() > 8 {
                    return Err(OnnxImportError::ModelTooComplex("too many opset imports"));
                }
            }
            (7, Wire::Len(b)) => {
                saw_graph = true;
                model.graph = parse_graph(b)?;
            }
            (25, _) => model.has_functions = true,
            _ => {}
        }
    }
    if !saw_graph {
        return Err(OnnxImportError::Malformed("no graph"));
    }
    Ok(model)
}

fn parse_graph(bytes: &[u8]) -> Result<RawGraph> {
    let mut graph = RawGraph::default();
    let mut reader = Reader::new(bytes);
    while let Some((field, wire)) = reader.next()? {
        match (field, wire) {
            (1, Wire::Len(b)) => {
                graph.nodes.push(parse_node(b)?);
                if graph.nodes.len() > MAX_NODES {
                    return Err(OnnxImportError::ModelTooComplex("too many nodes"));
                }
            }
            (5, Wire::Len(b)) => {
                graph.initializers.push(parse_tensor(b)?);
                if graph.initializers.len() > MAX_NODES * 4 {
                    return Err(OnnxImportError::ModelTooComplex("too many initializers"));
                }
            }
            (11, Wire::Len(b)) => graph.inputs.push(parse_value_info(b)?),
            (12, Wire::Len(b)) => graph.outputs.push(parse_value_info(b)?),
            (15, _) => return Err(OnnxImportError::UnsupportedFeature("sparse initializers")),
            _ => {}
        }
        if graph.inputs.len() > 256 || graph.outputs.len() > 256 {
            return Err(OnnxImportError::ModelTooComplex(
                "too many graph inputs or outputs",
            ));
        }
    }
    Ok(graph)
}

// ---------------------------------------------------------------------------
// Validation and shape inference
// ---------------------------------------------------------------------------

fn dtype_of(code: i32) -> Result<DType> {
    match code {
        1 => Ok(DType::Float32),
        7 => Ok(DType::Int64),
        other => Err(OnnxImportError::UnsupportedDType(other)),
    }
}

fn elements(shape: &[u64]) -> Option<u64> {
    shape
        .iter()
        .try_fold(1_u64, |acc, dim| acc.checked_mul(*dim))
}

fn tensor_bytes(name: &str, dtype: DType, shape: &[u64]) -> Result<u64> {
    if shape.len() > MAX_RANK {
        return Err(OnnxImportError::RankTooLarge(name.to_owned()));
    }
    let bytes = elements(shape)
        .and_then(|count| count.checked_mul(dtype.size()))
        .filter(|bytes| *bytes <= MAX_TENSOR_BYTES)
        .ok_or_else(|| OnnxImportError::TensorTooLarge(name.to_owned()))?;
    Ok(bytes)
}

fn static_shape(info: &RawValueInfo) -> Result<Vec<u64>> {
    if info.dims.is_empty() && info.elem_type == 0 {
        return Err(OnnxImportError::DynamicShape(info.name.clone()));
    }
    let dims: Option<Vec<u64>> = info.dims.iter().copied().collect();
    let dims = dims
        .filter(|dims| dims.iter().all(|dim| *dim > 0))
        .ok_or_else(|| OnnxImportError::DynamicShape(info.name.clone()))?;
    Ok(dims)
}

fn convert_initializer(raw: RawTensor) -> Result<Initializer> {
    let bad = |reason| OnnxImportError::BadInitializer {
        name: raw.name.clone(),
        reason,
    };
    if raw.name.is_empty() {
        return Err(bad("it has no name"));
    }
    if raw.external {
        return Err(OnnxImportError::UnsupportedFeature("external tensor data"));
    }
    if raw.other_typed_data {
        return Err(bad("it uses an unsupported data encoding"));
    }
    let dtype = dtype_of(raw.data_type)?;
    if raw.dims.len() > MAX_RANK {
        return Err(OnnxImportError::RankTooLarge(raw.name.clone()));
    }
    if raw
        .dims
        .iter()
        .any(|dim| *dim == 0 || i64::try_from(*dim).is_err())
    {
        return Err(bad("a dimension is zero or negative"));
    }
    let expected = tensor_bytes(&raw.name, dtype, &raw.dims)?;
    let data = match (raw.raw, raw.floats.is_empty(), raw.int64s.is_empty()) {
        (Some(raw_data), true, true) => raw_data,
        (None, false, true) if dtype == DType::Float32 => raw.floats,
        (None, true, false) if dtype == DType::Int64 => raw.int64s,
        (None, true, true) => return Err(bad("it has no data")),
        _ => return Err(bad("its data does not match its element type")),
    };
    if data.len() as u64 != expected {
        return Err(bad("its data length does not match its shape"));
    }
    Ok(Initializer {
        name: raw.name,
        dtype,
        shape: raw.dims,
        data,
    })
}

fn broadcast(a: &[u64], b: &[u64]) -> Option<Vec<u64>> {
    let rank = a.len().max(b.len());
    let mut out = vec![0; rank];
    for i in 0..rank {
        let x = if i < rank - a.len() {
            1
        } else {
            a[i - (rank - a.len())]
        };
        let y = if i < rank - b.len() {
            1
        } else {
            b[i - (rank - b.len())]
        };
        out[i] = match (x, y) {
            (x, y) if x == y => x,
            (1, y) => y,
            (x, 1) => x,
            _ => return None,
        };
    }
    Some(out)
}

struct Attrs {
    op: String,
    map: BTreeMap<String, Attr>,
}

impl Attrs {
    fn int(&self, key: &str, default: i64) -> i64 {
        match self.map.get(key) {
            Some(Attr::Int(v)) => *v,
            _ => default,
        }
    }
    fn float(&self, key: &str, default: f32) -> f32 {
        match self.map.get(key) {
            Some(Attr::Float(v)) => *v,
            _ => default,
        }
    }
}

fn convert_attrs(op: &str, raw: Vec<RawAttr>, allowed: &[&str]) -> Result<BTreeMap<String, Attr>> {
    let mut map = BTreeMap::new();
    for attr in raw {
        let refuse = || OnnxImportError::UnsupportedAttribute {
            op: op.to_owned(),
            attribute: attr.name.clone(),
        };
        if attr.forbidden.is_some() || !allowed.contains(&attr.name.as_str()) {
            return Err(refuse());
        }
        let value = match attr.kind {
            1 => Attr::Float(attr.f.ok_or_else(refuse)?),
            2 => Attr::Int(attr.i.ok_or_else(refuse)?),
            3 => Attr::Str(text(&attr.s.ok_or_else(refuse)?)?),
            7 => Attr::Ints(attr.ints.iter().map(|v| v.cast_signed()).collect()),
            _ => return Err(refuse()),
        };
        if map.insert(attr.name.clone(), value).is_some() {
            return Err(OnnxImportError::Malformed("an attribute is repeated"));
        }
    }
    Ok(map)
}

fn mismatch(node: &str, reason: &'static str) -> OnnxImportError {
    OnnxImportError::ShapeMismatch {
        node: node.to_owned(),
        reason,
    }
}

fn axis(node: &str, value: i64, rank: usize) -> Result<usize> {
    let rank_i = i64::try_from(rank).unwrap_or(i64::MAX);
    let normalized = if value < 0 { value + rank_i } else { value };
    usize::try_from(normalized)
        .ok()
        .filter(|axis| *axis < rank)
        .ok_or_else(|| mismatch(node, "axis is out of range"))
}

/// Imports a model. See the module documentation for what is accepted.
pub fn import_onnx(bytes: &[u8]) -> Result<ImportedModel> {
    if bytes.len() > MAX_MODEL_BYTES {
        return Err(OnnxImportError::TooLarge);
    }
    let model = parse_model(bytes)?;
    if model.has_functions {
        return Err(OnnxImportError::UnsupportedFeature("model-local functions"));
    }
    let mut opset = None;
    for (domain, version) in &model.opsets {
        if !(domain.is_empty() || domain == "ai.onnx") {
            return Err(OnnxImportError::UnsupportedDomain(domain.clone()));
        }
        if opset.replace(*version).is_some() {
            return Err(OnnxImportError::Malformed(
                "the default opset is imported twice",
            ));
        }
    }
    let opset = opset.ok_or(OnnxImportError::Malformed("no opset import"))?;
    if !(MIN_OPSET..=MAX_OPSET).contains(&opset) {
        return Err(OnnxImportError::UnsupportedOpset(opset));
    }

    let graph = model.graph;
    let mut defined: HashMap<String, (DType, Vec<u64>)> = HashMap::new();
    let mut initializers = Vec::new();
    let mut parameter_bytes = 0_u64;
    for raw in graph.initializers {
        let init = convert_initializer(raw)?;
        parameter_bytes = parameter_bytes
            .checked_add(init.data.len() as u64)
            .filter(|total| *total <= MAX_MODEL_BYTES as u64)
            .ok_or(OnnxImportError::ResourceLimit("parameter bytes"))?;
        if defined
            .insert(init.name.clone(), (init.dtype, init.shape.clone()))
            .is_some()
        {
            return Err(OnnxImportError::DuplicateName(init.name));
        }
        initializers.push(init);
    }

    let mut inputs = Vec::new();
    for info in &graph.inputs {
        if info.name.is_empty() {
            return Err(OnnxImportError::Malformed("an input has no name"));
        }
        // Older files list initializers among the inputs. They are not runtime inputs.
        if defined.contains_key(&info.name) {
            continue;
        }
        if info.elem_type != 1 {
            return Err(OnnxImportError::UnsupportedDType(info.elem_type));
        }
        let shape = static_shape(info)?;
        tensor_bytes(&info.name, DType::Float32, &shape)?;
        if defined
            .insert(info.name.clone(), (DType::Float32, shape.clone()))
            .is_some()
        {
            return Err(OnnxImportError::DuplicateName(info.name.clone()));
        }
        inputs.push(ModelTensor {
            name: info.name.clone(),
            shape,
        });
    }
    if inputs.is_empty() || graph.outputs.is_empty() {
        return Err(OnnxImportError::Malformed(
            "the graph needs an input and an output",
        ));
    }
    if graph.nodes.is_empty() {
        return Err(OnnxImportError::Malformed("the graph has no nodes"));
    }

    let mut nodes = Vec::new();
    let mut intermediate_bytes = 0_u64;
    let mut estimated_macs = 0_u64;
    let mut seen_outputs = HashSet::new();
    for raw in graph.nodes {
        if !(raw.domain.is_empty() || raw.domain == "ai.onnx") {
            return Err(OnnxImportError::UnsupportedDomain(raw.domain));
        }
        if !ALLOWED_OPS.contains(&raw.op.as_str()) {
            return Err(OnnxImportError::UnsupportedOperator(raw.op));
        }
        let op = raw.op.clone();
        let label = raw.outputs.first().cloned().unwrap_or_else(|| op.clone());
        if raw.outputs.len() != 1 || raw.outputs[0].is_empty() {
            return Err(mismatch(
                &label,
                "a node must have exactly one named output",
            ));
        }
        let output = raw.outputs[0].clone();
        if !seen_outputs.insert(output.clone()) || defined.contains_key(&output) {
            return Err(OnnxImportError::DuplicateName(output));
        }
        let allowed_attrs: &[&str] = match op.as_str() {
            "Gemm" => &["alpha", "beta", "transA", "transB"],
            "Softmax" | "Concat" => &["axis"],
            "Transpose" => &["perm"],
            "Reshape" => &["allowzero"],
            "Gelu" => &["approximate"],
            _ => &[],
        };
        let attrs = Attrs {
            op: op.clone(),
            map: convert_attrs(&op, raw.attrs, allowed_attrs)?,
        };
        let mut operands = Vec::new();
        for input in &raw.inputs {
            let (dtype, shape) = defined
                .get(input)
                .ok_or_else(|| OnnxImportError::UndefinedValue(input.clone()))?;
            operands.push((*dtype, shape.clone()));
        }
        // Only a Reshape's shape operand may be an integer tensor; everything else is float.
        for (position, (dtype, _)) in operands.iter().enumerate() {
            let is_shape_operand = op == "Reshape" && position == 1;
            if (*dtype == DType::Int64) != is_shape_operand {
                return Err(mismatch(&label, "an operand has the wrong element type"));
            }
        }
        let arity = |expected: &[usize]| -> Result<()> {
            if expected.contains(&operands.len()) {
                Ok(())
            } else {
                Err(mismatch(&label, "wrong number of inputs"))
            }
        };
        let out_shape: Vec<u64> = match op.as_str() {
            "Relu" | "Gelu" | "Tanh" | "Exp" | "Log" | "Identity" => {
                arity(&[1])?;
                if op == "Gelu"
                    && let Some(Attr::Str(kind)) = attrs.map.get("approximate")
                    && kind != "none"
                    && kind != "tanh"
                {
                    return Err(mismatch(&label, "unknown Gelu approximation"));
                }
                operands[0].1.clone()
            }
            "Softmax" => {
                arity(&[1])?;
                let rank = operands[0].1.len();
                axis(&label, attrs.int("axis", -1), rank)?;
                operands[0].1.clone()
            }
            "Add" | "Mul" => {
                arity(&[2])?;
                broadcast(&operands[0].1, &operands[1].1)
                    .ok_or_else(|| mismatch(&label, "shapes do not broadcast"))?
            }
            "MatMul" => {
                arity(&[2])?;
                let (lhs, rhs) = (&operands[0].1, &operands[1].1);
                if lhs.len() != 2 || rhs.len() != 2 || lhs[1] != rhs[0] {
                    return Err(mismatch(
                        &label,
                        "MatMul needs 2-D operands with a shared inner size",
                    ));
                }
                estimated_macs = estimated_macs
                    .saturating_add(lhs[0].saturating_mul(lhs[1]).saturating_mul(rhs[1]));
                vec![lhs[0], rhs[1]]
            }
            "Gemm" => {
                arity(&[2, 3])?;
                #[expect(
                    clippy::float_cmp,
                    reason = "only a factor of exactly 1 leaves the result unchanged"
                )]
                let scaled = attrs.float("alpha", 1.0) != 1.0 || attrs.float("beta", 1.0) != 1.0;
                if scaled {
                    return Err(OnnxImportError::UnsupportedAttribute {
                        op: attrs.op,
                        attribute: "alpha/beta other than 1".into(),
                    });
                }
                let trans_a = attrs.int("transA", 0);
                let trans_b = attrs.int("transB", 0);
                if !matches!(trans_a, 0 | 1) || !matches!(trans_b, 0 | 1) {
                    return Err(mismatch(&label, "transA and transB must be 0 or 1"));
                }
                let (lhs, rhs) = (&operands[0].1, &operands[1].1);
                if lhs.len() != 2 || rhs.len() != 2 {
                    return Err(mismatch(&label, "Gemm needs 2-D operands"));
                }
                let (rows, inner) = if trans_a == 1 {
                    (lhs[1], lhs[0])
                } else {
                    (lhs[0], lhs[1])
                };
                let (inner_rhs, cols) = if trans_b == 1 {
                    (rhs[1], rhs[0])
                } else {
                    (rhs[0], rhs[1])
                };
                if inner != inner_rhs {
                    return Err(mismatch(&label, "Gemm inner sizes differ"));
                }
                if let Some((_, c)) = operands.get(2)
                    && broadcast(c, &[rows, cols]).as_deref() != Some(&[rows, cols][..])
                {
                    return Err(mismatch(
                        &label,
                        "Gemm bias does not broadcast to the result",
                    ));
                }
                estimated_macs =
                    estimated_macs.saturating_add(rows.saturating_mul(inner).saturating_mul(cols));
                vec![rows, cols]
            }
            "Transpose" => {
                arity(&[1])?;
                let shape = &operands[0].1;
                let perm: Vec<usize> = match attrs.map.get("perm") {
                    Some(Attr::Ints(perm)) => perm
                        .iter()
                        .map(|p| {
                            usize::try_from(*p).map_err(|_| mismatch(&label, "bad permutation"))
                        })
                        .collect::<Result<_>>()?,
                    _ => (0..shape.len()).rev().collect(),
                };
                let mut sorted = perm.clone();
                sorted.sort_unstable();
                if perm.len() != shape.len() || sorted != (0..shape.len()).collect::<Vec<_>>() {
                    return Err(mismatch(
                        &label,
                        "perm is not a permutation of the dimensions",
                    ));
                }
                perm.iter().map(|p| shape[*p]).collect()
            }
            "Concat" => {
                if operands.len() < 2 {
                    return Err(mismatch(&label, "Concat needs at least two inputs"));
                }
                let rank = operands[0].1.len();
                let ax = axis(&label, attrs.int("axis", 0), rank)?;
                let mut out = operands[0].1.clone();
                for (_, shape) in &operands[1..] {
                    if shape.len() != rank
                        || shape
                            .iter()
                            .enumerate()
                            .any(|(i, d)| i != ax && *d != out[i])
                    {
                        return Err(mismatch(&label, "Concat operands differ outside the axis"));
                    }
                    out[ax] = out[ax]
                        .checked_add(shape[ax])
                        .ok_or_else(|| mismatch(&label, "Concat size overflows"))?;
                }
                out
            }
            "Reshape" => {
                arity(&[2])?;
                if attrs.int("allowzero", 0) != 0 {
                    return Err(OnnxImportError::UnsupportedAttribute {
                        op: attrs.op,
                        attribute: "allowzero".into(),
                    });
                }
                let shape_name = &raw.inputs[1];
                let init = initializers
                    .iter()
                    .find(|init| &init.name == shape_name)
                    .ok_or_else(|| mismatch(&label, "the target shape must be a constant"))?;
                let mut wanted: Vec<i64> = init
                    .data
                    .chunks_exact(8)
                    .map(|chunk| i64::from_le_bytes(chunk.try_into().unwrap_or_default()))
                    .collect();
                if wanted.is_empty() || wanted.len() > MAX_RANK {
                    return Err(mismatch(&label, "the target shape has an unsupported rank"));
                }
                // With allowzero=0, a 0 copies the input's dimension at the same position.
                for (i, d) in wanted.iter_mut().enumerate() {
                    if *d == 0 {
                        *d = operands[0]
                            .1
                            .get(i)
                            .and_then(|dim| i64::try_from(*dim).ok())
                            .ok_or_else(|| {
                                mismatch(&label, "a 0 dimension has no input dimension to copy")
                            })?;
                    }
                }
                let total =
                    elements(&operands[0].1).ok_or_else(|| mismatch(&label, "size overflows"))?;
                let unknown = wanted.iter().filter(|d| **d == -1).count();
                if unknown > 1 || wanted.iter().any(|d| *d == 0 || *d < -1) {
                    return Err(mismatch(
                        &label,
                        "the target shape has a zero or several unknown dimensions",
                    ));
                }
                let known: u64 = wanted
                    .iter()
                    .filter(|d| **d > 0)
                    .try_fold(1_u64, |acc, d| acc.checked_mul(d.cast_unsigned()))
                    .ok_or_else(|| mismatch(&label, "size overflows"))?;
                if known == 0
                    || (unknown == 0 && known != total)
                    || (unknown == 1 && total % known != 0)
                {
                    return Err(mismatch(
                        &label,
                        "the target shape does not fit the element count",
                    ));
                }
                wanted
                    .iter()
                    .map(|d| {
                        if *d == -1 {
                            total / known
                        } else {
                            d.cast_unsigned()
                        }
                    })
                    .collect()
            }
            _ => return Err(OnnxImportError::UnsupportedOperator(op)),
        };
        let bytes = tensor_bytes(&output, DType::Float32, &out_shape)?;
        intermediate_bytes = intermediate_bytes
            .checked_add(bytes)
            .filter(|total| *total <= MAX_INTERMEDIATE_BYTES)
            .ok_or(OnnxImportError::ResourceLimit("intermediate tensor bytes"))?;
        defined.insert(output.clone(), (DType::Float32, out_shape.clone()));
        nodes.push(ImportedNode {
            op,
            inputs: raw.inputs,
            output,
            output_shape: out_shape,
            attributes: attrs.map,
        });
    }

    let mut outputs = Vec::new();
    for info in &graph.outputs {
        if info.elem_type != 1 {
            return Err(OnnxImportError::UnsupportedDType(info.elem_type));
        }
        let declared = static_shape(info)?;
        let (_, inferred) = defined
            .get(&info.name)
            .ok_or_else(|| OnnxImportError::UndefinedValue(info.name.clone()))?;
        if !seen_outputs.contains(&info.name) {
            return Err(OnnxImportError::Malformed(
                "a graph output is not produced by a node",
            ));
        }
        if *inferred != declared {
            return Err(mismatch(
                &info.name,
                "the declared output shape differs from the inferred one",
            ));
        }
        outputs.push(ModelTensor {
            name: info.name.clone(),
            shape: declared,
        });
    }

    Ok(ImportedModel {
        model_sha256: sha256_digest(bytes),
        opset,
        inputs,
        outputs,
        initializers,
        nodes,
        parameter_bytes,
        intermediate_bytes,
        estimated_macs,
    })
}

/// Builds real ONNX bytes for tests here and in the lowering module.
#[cfg(test)]
pub(crate) mod fixtures {
    pub(crate) fn varint(mut value: u64, out: &mut Vec<u8>) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }
    pub(crate) fn field_varint(field: u32, value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        varint(u64::from(field) << 3, &mut out);
        varint(value, &mut out);
        out
    }
    pub(crate) fn field_bytes(field: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        varint((u64::from(field) << 3) | 2, &mut out);
        varint(data.len() as u64, &mut out);
        out.extend_from_slice(data);
        out
    }
    pub(crate) fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
        parts.concat()
    }

    pub(crate) fn value_info(name: &str, dims: &[Option<u64>]) -> Vec<u8> {
        let dims_msg: Vec<u8> = dims
            .iter()
            .flat_map(|dim| match dim {
                Some(v) => field_bytes(1, &field_varint(1, *v)),
                None => field_bytes(1, &field_bytes(2, b"N")),
            })
            .collect();
        let tensor = cat(&[field_varint(1, 1), field_bytes(2, &dims_msg)]);
        let type_proto = field_bytes(1, &tensor);
        cat(&[field_bytes(1, name.as_bytes()), field_bytes(2, &type_proto)])
    }
    pub(crate) fn fixed(name: &str, dims: &[u64]) -> Vec<u8> {
        let dims: Vec<Option<u64>> = dims.iter().map(|d| Some(*d)).collect();
        value_info(name, &dims)
    }

    pub(crate) fn float_init(name: &str, dims: &[u64], values: &[f32]) -> Vec<u8> {
        let mut parts: Vec<Vec<u8>> = dims.iter().map(|d| field_varint(1, *d)).collect();
        parts.push(field_varint(2, 1));
        parts.push(field_bytes(8, name.as_bytes()));
        let raw: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        parts.push(field_bytes(9, &raw));
        cat(&parts)
    }
    pub(crate) fn int_init(name: &str, values: &[i64]) -> Vec<u8> {
        let raw: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        cat(&[
            field_varint(1, values.len() as u64),
            field_varint(2, 7),
            field_bytes(8, name.as_bytes()),
            field_bytes(9, &raw),
        ])
    }

    pub(crate) fn node(op: &str, inputs: &[&str], output: &str, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut parts: Vec<Vec<u8>> = inputs
            .iter()
            .map(|i| field_bytes(1, i.as_bytes()))
            .collect();
        parts.push(field_bytes(2, output.as_bytes()));
        parts.push(field_bytes(4, op.as_bytes()));
        parts.extend(attrs.iter().map(|a| field_bytes(5, a)));
        cat(&parts)
    }
    pub(crate) fn attr_int(name: &str, value: i64) -> Vec<u8> {
        cat(&[
            field_bytes(1, name.as_bytes()),
            field_varint(3, value.cast_unsigned()),
            field_varint(20, 2),
        ])
    }
    pub(crate) fn attr_ints(name: &str, values: &[i64]) -> Vec<u8> {
        let mut parts = vec![field_bytes(1, name.as_bytes())];
        parts.extend(values.iter().map(|v| field_varint(8, v.cast_unsigned())));
        parts.push(field_varint(20, 7));
        cat(&parts)
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "callers build the value in place"
    )]
    pub(crate) fn model(
        opsets: &[(&str, i64)],
        nodes: Vec<Vec<u8>>,
        inits: Vec<Vec<u8>>,
        ins: Vec<Vec<u8>>,
        outs: Vec<Vec<u8>>,
    ) -> Vec<u8> {
        let mut graph: Vec<Vec<u8>> = nodes.iter().map(|n| field_bytes(1, n)).collect();
        graph.extend(inits.iter().map(|t| field_bytes(5, t)));
        graph.extend(ins.iter().map(|i| field_bytes(11, i)));
        graph.extend(outs.iter().map(|o| field_bytes(12, o)));
        let mut parts = vec![field_varint(1, 9)];
        parts.extend(opsets.iter().map(|(d, v)| {
            field_bytes(
                8,
                &cat(&[
                    field_bytes(1, d.as_bytes()),
                    field_varint(2, v.cast_unsigned()),
                ]),
            )
        }));
        parts.push(field_bytes(7, &cat(&graph)));
        cat(&parts)
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    /// y = relu(x[2,3] @ w[3,4] + b[4]) as Gemm then Relu, then Softmax.
    fn mlp() -> Vec<u8> {
        model(
            &[("", 17)],
            vec![
                node("Gemm", &["x", "w", "b"], "h", &[]),
                node("Relu", &["h"], "r", &[]),
                node("Softmax", &["r"], "y", &[attr_int("axis", 1)]),
            ],
            vec![
                float_init("w", &[3, 4], &[0.5; 12]),
                float_init("b", &[4], &[0.0; 4]),
            ],
            vec![fixed("x", &[2, 3])],
            vec![fixed("y", &[2, 4])],
        )
    }

    #[test]
    fn a_small_network_imports_with_inferred_shapes_and_resource_estimates() {
        let imported = import_onnx(&mlp()).unwrap();
        assert_eq!(imported.opset, 17);
        assert_eq!(imported.nodes.len(), 3);
        assert_eq!(imported.nodes[0].output_shape, vec![2, 4]);
        assert_eq!(
            imported.inputs,
            vec![ModelTensor {
                name: "x".into(),
                shape: vec![2, 3]
            }]
        );
        assert_eq!(imported.estimated_macs, 2 * 3 * 4);
        assert_eq!(imported.parameter_bytes, (12 + 4) * 4);
        assert_eq!(imported.intermediate_bytes, 3 * 2 * 4 * 4);
        assert!(imported.model_sha256.starts_with("sha256:"));
        assert_eq!(
            imported,
            import_onnx(&mlp()).unwrap(),
            "import is deterministic"
        );
    }

    #[test]
    fn matmul_transpose_reshape_and_concat_infer_their_shapes() {
        let bytes = model(
            &[("ai.onnx", 13)],
            vec![
                node("Transpose", &["x"], "t", &[attr_ints("perm", &[1, 0])]),
                node("MatMul", &["x", "t"], "m", &[]),
                node("Reshape", &["m", "shape"], "r", &[]),
                node("Concat", &["r", "r"], "c", &[attr_int("axis", 1)]),
            ],
            vec![int_init("shape", &[-1, 2])],
            vec![fixed("x", &[2, 3])],
            vec![fixed("c", &[2, 4])],
        );
        let imported = import_onnx(&bytes).unwrap();
        assert_eq!(imported.nodes[0].output_shape, vec![3, 2]);
        assert_eq!(imported.nodes[1].output_shape, vec![2, 2]);
        assert_eq!(imported.nodes[2].output_shape, vec![2, 2]);
        assert_eq!(imported.nodes[3].output_shape, vec![2, 4]);
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "callers build the value in place"
    )]
    fn refuses(bytes: Vec<u8>) -> OnnxImportError {
        import_onnx(&bytes).unwrap_err()
    }

    #[test]
    fn a_reshape_zero_copies_the_input_dimension() {
        let bytes = model(
            &[("", 17)],
            vec![node("Reshape", &["x", "s"], "y", &[])],
            vec![int_init("s", &[0, 12])],
            vec![fixed("x", &[2, 3, 4])],
            vec![fixed("y", &[2, 12])],
        );
        assert_eq!(
            import_onnx(&bytes).unwrap().nodes[0].output_shape,
            vec![2, 12]
        );
    }

    #[test]
    fn unsupported_operators_and_custom_domains_are_refused_by_name() {
        let conv = model(
            &[("", 17)],
            vec![node("Conv", &["x"], "y", &[])],
            vec![],
            vec![fixed("x", &[1, 1])],
            vec![fixed("y", &[1, 1])],
        );
        assert_eq!(
            refuses(conv),
            OnnxImportError::UnsupportedOperator("Conv".into())
        );

        let custom_opset = model(
            &[("", 17), ("com.microsoft", 1)],
            vec![node("Relu", &["x"], "y", &[])],
            vec![],
            vec![fixed("x", &[1])],
            vec![fixed("y", &[1])],
        );
        assert_eq!(
            refuses(custom_opset),
            OnnxImportError::UnsupportedDomain("com.microsoft".into())
        );

        let custom_node = {
            let mut n = node("Relu", &["x"], "y", &[]);
            n.extend(field_bytes(7, b"my.domain"));
            model(
                &[("", 17)],
                vec![n],
                vec![],
                vec![fixed("x", &[1])],
                vec![fixed("y", &[1])],
            )
        };
        assert_eq!(
            refuses(custom_node),
            OnnxImportError::UnsupportedDomain("my.domain".into())
        );
    }

    #[test]
    fn opset_range_and_missing_opset_are_checked() {
        for version in [12, 22] {
            let bytes = model(
                &[("", version)],
                vec![node("Relu", &["x"], "y", &[])],
                vec![],
                vec![fixed("x", &[1])],
                vec![fixed("y", &[1])],
            );
            assert_eq!(refuses(bytes), OnnxImportError::UnsupportedOpset(version));
        }
        let none = model(
            &[],
            vec![node("Relu", &["x"], "y", &[])],
            vec![],
            vec![fixed("x", &[1])],
            vec![fixed("y", &[1])],
        );
        assert!(matches!(refuses(none), OnnxImportError::Malformed(_)));
    }

    #[test]
    fn dynamic_shapes_and_non_float_inputs_are_refused() {
        let dynamic = model(
            &[("", 17)],
            vec![node("Relu", &["x"], "y", &[])],
            vec![],
            vec![value_info("x", &[None, Some(3)])],
            vec![fixed("y", &[1, 3])],
        );
        assert_eq!(refuses(dynamic), OnnxImportError::DynamicShape("x".into()));

        let mut int_input = value_info("x", &[Some(2)]);
        // Rewrite elem_type 1 (float) to 6 (int32) inside the encoded type.
        let at = int_input
            .windows(2)
            .position(|w| w == [0x08, 0x01])
            .unwrap();
        int_input[at + 1] = 6;
        let bytes = model(
            &[("", 17)],
            vec![node("Relu", &["x"], "y", &[])],
            vec![],
            vec![int_input],
            vec![fixed("y", &[2])],
        );
        assert_eq!(refuses(bytes), OnnxImportError::UnsupportedDType(6));
    }

    #[test]
    fn graph_structure_errors_are_refused() {
        let undefined = model(
            &[("", 17)],
            vec![node("Relu", &["ghost"], "y", &[])],
            vec![],
            vec![fixed("x", &[1])],
            vec![fixed("y", &[1])],
        );
        assert_eq!(
            refuses(undefined),
            OnnxImportError::UndefinedValue("ghost".into())
        );

        let reused = model(
            &[("", 17)],
            vec![
                node("Relu", &["x"], "y", &[]),
                node("Tanh", &["x"], "y", &[]),
            ],
            vec![],
            vec![fixed("x", &[1])],
            vec![fixed("y", &[1])],
        );
        assert_eq!(refuses(reused), OnnxImportError::DuplicateName("y".into()));

        let wrong_output = model(
            &[("", 17)],
            vec![node("Relu", &["x"], "y", &[])],
            vec![],
            vec![fixed("x", &[2])],
            vec![fixed("y", &[3])],
        );
        assert!(matches!(
            refuses(wrong_output),
            OnnxImportError::ShapeMismatch { .. }
        ));

        let missing_output = model(
            &[("", 17)],
            vec![node("Relu", &["x"], "y", &[])],
            vec![],
            vec![fixed("x", &[2])],
            vec![fixed("z", &[2])],
        );
        assert_eq!(
            refuses(missing_output),
            OnnxImportError::UndefinedValue("z".into())
        );
    }

    #[test]
    fn shape_errors_in_operators_are_refused() {
        let bad_matmul = model(
            &[("", 17)],
            vec![node("MatMul", &["a", "b"], "y", &[])],
            vec![],
            vec![fixed("a", &[2, 3]), fixed("b", &[4, 5])],
            vec![fixed("y", &[2, 5])],
        );
        assert!(matches!(
            refuses(bad_matmul),
            OnnxImportError::ShapeMismatch { .. }
        ));

        let bad_broadcast = model(
            &[("", 17)],
            vec![node("Add", &["a", "b"], "y", &[])],
            vec![],
            vec![fixed("a", &[2, 3]), fixed("b", &[4])],
            vec![fixed("y", &[2, 3])],
        );
        assert!(matches!(
            refuses(bad_broadcast),
            OnnxImportError::ShapeMismatch { .. }
        ));

        let bad_reshape = model(
            &[("", 17)],
            vec![node("Reshape", &["x", "s"], "y", &[])],
            vec![int_init("s", &[4, 2])],
            vec![fixed("x", &[2, 3])],
            vec![fixed("y", &[4, 2])],
        );
        assert!(matches!(
            refuses(bad_reshape),
            OnnxImportError::ShapeMismatch { .. }
        ));

        let bad_perm = model(
            &[("", 17)],
            vec![node(
                "Transpose",
                &["x"],
                "y",
                &[attr_ints("perm", &[0, 0])],
            )],
            vec![],
            vec![fixed("x", &[2, 3])],
            vec![fixed("y", &[2, 3])],
        );
        assert!(matches!(
            refuses(bad_perm),
            OnnxImportError::ShapeMismatch { .. }
        ));
    }

    #[test]
    fn attributes_outside_the_allowlist_are_refused() {
        let unknown = model(
            &[("", 17)],
            vec![node("Relu", &["x"], "y", &[attr_int("alpha", 1)])],
            vec![],
            vec![fixed("x", &[1])],
            vec![fixed("y", &[1])],
        );
        assert!(matches!(
            refuses(unknown),
            OnnxImportError::UnsupportedAttribute { .. }
        ));

        let scaled_gemm = {
            let alpha = cat(&[
                field_bytes(1, b"alpha"),
                {
                    let mut f = Vec::new();
                    varint((2 << 3) | 5, &mut f);
                    f.extend_from_slice(&2.0_f32.to_le_bytes());
                    f
                },
                field_varint(20, 1),
            ]);
            model(
                &[("", 17)],
                vec![node("Gemm", &["a", "b"], "y", &[alpha])],
                vec![float_init("b", &[3, 2], &[1.0; 6])],
                vec![fixed("a", &[1, 3])],
                vec![fixed("y", &[1, 2])],
            )
        };
        assert!(matches!(
            refuses(scaled_gemm),
            OnnxImportError::UnsupportedAttribute { .. }
        ));

        let subgraph = {
            let graph_attr = cat(&[
                field_bytes(1, b"axis"),
                field_bytes(6, b""),
                field_varint(20, 5),
            ]);
            model(
                &[("", 17)],
                vec![node("Softmax", &["x"], "y", &[graph_attr])],
                vec![],
                vec![fixed("x", &[2])],
                vec![fixed("y", &[2])],
            )
        };
        assert!(matches!(
            refuses(subgraph),
            OnnxImportError::UnsupportedAttribute { .. }
        ));
    }

    #[test]
    fn initializer_problems_are_refused() {
        let short = model(
            &[("", 17)],
            vec![node("Add", &["x", "b"], "y", &[])],
            vec![float_init("b", &[3], &[1.0, 2.0])],
            vec![fixed("x", &[3])],
            vec![fixed("y", &[3])],
        );
        assert!(matches!(
            refuses(short),
            OnnxImportError::BadInitializer { .. }
        ));

        let external = {
            let tensor = cat(&[
                field_varint(1, 1),
                field_varint(2, 1),
                field_bytes(8, b"b"),
                field_bytes(13, b"key"),
                field_varint(14, 1),
            ]);
            model(
                &[("", 17)],
                vec![node("Add", &["x", "b"], "y", &[])],
                vec![tensor],
                vec![fixed("x", &[1])],
                vec![fixed("y", &[1])],
            )
        };
        assert_eq!(
            refuses(external),
            OnnxImportError::UnsupportedFeature("external tensor data")
        );

        let half = {
            let tensor = cat(&[
                field_varint(1, 1),
                field_varint(2, 10),
                field_bytes(8, b"b"),
                field_bytes(9, &[0, 0]),
            ]);
            model(
                &[("", 17)],
                vec![node("Add", &["x", "b"], "y", &[])],
                vec![tensor],
                vec![fixed("x", &[1])],
                vec![fixed("y", &[1])],
            )
        };
        assert_eq!(refuses(half), OnnxImportError::UnsupportedDType(10));
    }

    #[test]
    fn size_and_complexity_limits_hold() {
        assert_eq!(
            import_onnx(&vec![0_u8; MAX_MODEL_BYTES + 1]).unwrap_err(),
            OnnxImportError::TooLarge
        );

        let nodes: Vec<Vec<u8>> = (0..=MAX_NODES)
            .map(|i| node("Relu", &[if i == 0 { "x" } else { "p" }], "p", &[]))
            .collect();
        let many = model(
            &[("", 17)],
            nodes,
            vec![],
            vec![fixed("x", &[1])],
            vec![fixed("p", &[1])],
        );
        assert!(matches!(refuses(many), OnnxImportError::ModelTooComplex(_)));

        let huge = model(
            &[("", 17)],
            vec![node("Relu", &["x"], "y", &[])],
            vec![],
            vec![fixed("x", &[1 << 20, 1 << 10])],
            vec![fixed("y", &[1 << 20, 1 << 10])],
        );
        assert_eq!(refuses(huge), OnnxImportError::TensorTooLarge("x".into()));

        let deep = model(
            &[("", 17)],
            vec![node("Relu", &["x"], "y", &[])],
            vec![],
            vec![fixed("x", &[1, 1, 1, 1, 1, 1, 1])],
            vec![fixed("y", &[1, 1, 1, 1, 1, 1, 1])],
        );
        assert_eq!(refuses(deep), OnnxImportError::RankTooLarge("x".into()));
    }

    #[test]
    fn functions_and_malformed_bytes_are_refused_without_panicking() {
        let mut with_function = mlp();
        with_function.extend(field_bytes(25, b"fn"));
        assert_eq!(
            refuses(with_function),
            OnnxImportError::UnsupportedFeature("model-local functions")
        );

        let valid = mlp();
        for cut in (0..valid.len()).step_by(7) {
            // A truncated file must be refused or accepted, never crash.
            let _ = import_onnx(&valid[..cut]);
        }
        assert!(matches!(
            refuses(vec![0xff; 12]),
            OnnxImportError::Malformed(_)
        ));
        assert!(matches!(refuses(vec![0x00]), OnnxImportError::Malformed(_)));
        assert!(matches!(refuses(Vec::new()), OnnxImportError::Malformed(_)));
    }
}
