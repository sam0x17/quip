//! Synthetic GGUF files for tests: a header with metadata and a tensor
//! table, and a declared length for the data section that is never written.

use super::{DEFAULT_ALIGNMENT, GgmlType, MAGIC};
use std::{fs, io, path::Path};

/// A metadata value; arrays hold one element type.
#[derive(Clone, Debug)]
pub(crate) enum Value {
    U8(u8),
    I8(i8),
    U16(u16),
    I16(i16),
    U32(u32),
    I32(i32),
    F32(f32),
    Bool(bool),
    Str(String),
    U64(u64),
    I64(i64),
    F64(f64),
    /// Element type number and elements.
    Array(u32, Vec<Value>),
}

impl Value {
    pub(crate) fn type_id(&self) -> u32 {
        match self {
            Self::U8(_) => 0,
            Self::I8(_) => 1,
            Self::U16(_) => 2,
            Self::I16(_) => 3,
            Self::U32(_) => 4,
            Self::I32(_) => 5,
            Self::F32(_) => 6,
            Self::Bool(_) => 7,
            Self::Str(_) => 8,
            Self::Array(..) => 9,
            Self::U64(_) => 10,
            Self::I64(_) => 11,
            Self::F64(_) => 12,
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::U8(value) => out.push(*value),
            Self::I8(value) => out.extend(value.to_le_bytes()),
            Self::U16(value) => out.extend(value.to_le_bytes()),
            Self::I16(value) => out.extend(value.to_le_bytes()),
            Self::U32(value) => out.extend(value.to_le_bytes()),
            Self::I32(value) => out.extend(value.to_le_bytes()),
            Self::F32(value) => out.extend(value.to_le_bytes()),
            Self::Bool(value) => out.push(u8::from(*value)),
            Self::Str(value) => write_string(out, value),
            Self::U64(value) => out.extend(value.to_le_bytes()),
            Self::I64(value) => out.extend(value.to_le_bytes()),
            Self::F64(value) => out.extend(value.to_le_bytes()),
            Self::Array(element_type, elements) => {
                out.extend(element_type.to_le_bytes());
                out.extend((elements.len() as u64).to_le_bytes());
                for element in elements {
                    element.write(out);
                }
            }
        }
    }
}

pub(crate) fn write_string(out: &mut Vec<u8>, text: &str) {
    out.extend((text.len() as u64).to_le_bytes());
    out.extend(text.as_bytes());
}

/// One tensor table entry. `offset` overrides the contiguous offset the
/// writer computes, to build invalid tables.
#[derive(Clone, Debug)]
pub(crate) struct Tensor {
    pub(crate) name: String,
    pub(crate) type_id: u32,
    pub(crate) shape: Vec<i64>,
    pub(crate) offset: Option<u64>,
}

impl Tensor {
    /// Bytes from the ggml type table; zero for an unknown type.
    pub(crate) fn bytes(&self) -> u64 {
        let Some(ggml_type) = GgmlType::from_id(self.type_id) else {
            return 0;
        };
        let elements = self.shape.iter().try_fold(1_u64, |product, extent| {
            u64::try_from(*extent)
                .ok()
                .and_then(|extent| product.checked_mul(extent))
        });
        elements.map_or(0, |elements| {
            elements / ggml_type.block_elements() * ggml_type.block_bytes()
        })
    }
}

/// A GGUF file to write.
#[derive(Clone, Debug)]
pub(crate) struct GgufFile {
    pub(crate) version: u32,
    pub(crate) metadata: Vec<(String, Value)>,
    pub(crate) tensors: Vec<Tensor>,
}

impl GgufFile {
    pub(crate) fn new() -> Self {
        Self {
            version: 3,
            metadata: Vec::new(),
            tensors: Vec::new(),
        }
    }

    pub(crate) fn with(mut self, key: &str, value: Value) -> Self {
        self.metadata.push((key.to_owned(), value));
        self
    }

    pub(crate) fn tensor(mut self, name: &str, ggml_type: GgmlType, shape: &[u64]) -> Self {
        self.tensors.push(Tensor {
            name: name.to_owned(),
            type_id: ggml_type.id(),
            shape: shape.iter().map(|extent| *extent as i64).collect(),
            offset: None,
        });
        self
    }

    /// `general.alignment` when it is a UINT32, as llama.cpp reads it.
    pub(crate) fn alignment(&self) -> u64 {
        self.metadata
            .iter()
            .find_map(|(key, value)| match (key.as_str(), value) {
                ("general.alignment", Value::U32(alignment)) if *alignment > 0 => {
                    Some(u64::from(*alignment))
                }
                _ => None,
            })
            .unwrap_or(DEFAULT_ALIGNMENT)
    }

    fn padded(&self, value: u64) -> u64 {
        value.div_ceil(self.alignment()) * self.alignment()
    }

    /// The header: magic, counts, metadata and the tensor table, padded to
    /// the alignment when there are tensors.
    pub(crate) fn header(&self) -> Vec<u8> {
        let mut out = self.header_unpadded();
        if !self.tensors.is_empty() {
            out.resize(self.padded(out.len() as u64) as usize, 0);
        }
        out
    }

    /// The header up to the end of the tensor table.
    pub(crate) fn header_unpadded(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend(MAGIC);
        out.extend(self.version.to_le_bytes());
        out.extend((self.tensors.len() as u64).to_le_bytes());
        out.extend((self.metadata.len() as u64).to_le_bytes());
        for (key, value) in &self.metadata {
            write_string(&mut out, key);
            out.extend(value.type_id().to_le_bytes());
            value.write(&mut out);
        }
        let mut offset = 0;
        for tensor in &self.tensors {
            write_string(&mut out, &tensor.name);
            out.extend((tensor.shape.len() as u32).to_le_bytes());
            for extent in &tensor.shape {
                out.extend(extent.to_le_bytes());
            }
            out.extend(tensor.type_id.to_le_bytes());
            out.extend(tensor.offset.unwrap_or(offset).to_le_bytes());
            offset = self.padded(offset + tensor.bytes());
        }
        out
    }

    /// The data section's length: every tensor padded, except the last.
    pub(crate) fn data_bytes(&self) -> u64 {
        let Some((last, rest)) = self.tensors.split_last() else {
            return 0;
        };
        rest.iter()
            .map(|tensor| self.padded(tensor.bytes()))
            .sum::<u64>()
            + last.bytes()
    }

    pub(crate) fn file_len(&self) -> u64 {
        self.header().len() as u64 + self.data_bytes()
    }

    /// Write the header and extend the file to its full length without
    /// writing the data, which stays a hole on file systems with sparse
    /// files.
    pub(crate) fn write_sparse(&self, path: &Path) -> io::Result<()> {
        fs::write(path, self.header())?;
        fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_len(self.file_len())
    }
}

/// The facts a golden summary records besides the tensor table.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SummaryFacts {
    pub(crate) file_bytes: u64,
    pub(crate) tensors: u64,
}

/// Rebuild a header from a golden summary (see `golden/`): its version,
/// architecture, block counts and tensor table, with `blk.<layers>.` lines
/// expanded in order.
pub(crate) fn from_summary(text: &str) -> (GgufFile, SummaryFacts) {
    let mut file = GgufFile::new();
    let mut architecture = String::new();
    let mut facts = SummaryFacts {
        file_bytes: 0,
        tensors: 0,
    };
    for line in text.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let number = || fields[1].parse::<u64>().unwrap();
        match fields[0] {
            "version" => file.version = number() as u32,
            "architecture" => {
                architecture = fields[1].to_owned();
                file = file.with("general.architecture", Value::Str(architecture.clone()));
            }
            "block_count" | "nextn_predict_layers" => {
                let key = format!("{architecture}.{}", fields[0]);
                file = file.with(&key, Value::U32(number() as u32));
            }
            "file_bytes" => facts.file_bytes = number(),
            "tensors" => facts.tensors = number(),
            name => {
                let ggml_type = GgmlType::from_name(fields[1])
                    .unwrap_or_else(|| panic!("unknown type in {line:?}"));
                let shape: Vec<u64> = fields[2..]
                    .iter()
                    .map(|extent| extent.parse().unwrap())
                    .collect();
                for name in expand(name) {
                    file = file.tensor(&name, ggml_type, &shape);
                }
            }
        }
    }
    (file, facts)
}

/// `v.blk.0-2,5.ln1.weight` names blocks 0, 1, 2 and 5.
fn expand(name: &str) -> Vec<String> {
    let Some(start) = name.find("blk.").map(|index| index + 4) else {
        return vec![name.to_owned()];
    };
    let (prefix, rest) = name.split_at(start);
    let (layers, suffix) = rest.split_once('.').unwrap();
    layers
        .split(',')
        .flat_map(|range| {
            let (first, last) = range.split_once('-').unwrap_or((range, range));
            first.parse::<u64>().unwrap()..=last.parse::<u64>().unwrap()
        })
        .map(|layer| format!("{prefix}{layer}.{suffix}"))
        .collect()
}
