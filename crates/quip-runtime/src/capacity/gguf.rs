//! Header-only GGUF reading: which tensors a llama.cpp model file holds and
//! where the pinned engine places them.
//!
//! [`GgufLayout::read`] reads a GGUF v2 or v3 header (the metadata and the
//! tensor table) and never the tensor data. It applies the checks of
//! `gguf.cpp` at the pinned llama.cpp revision: version, unique non-empty
//! keys and tensor names, at most four non-negative dimensions, known tensor
//! types whose rows are whole blocks, a power-of-two alignment, and tensor
//! offsets that are contiguous and padded to it. Every length the file
//! declares is checked against the file's length and [`HeaderLimits`] before
//! anything is read or allocated, so a truncated or hostile header fails
//! after a bounded read.
//!
//! [`PlacementRules`] classify each tensor as GPU-resident or host-side under
//! full offload. Sizes come from the type table of the same llama.cpp
//! revision, so a layout reproduces the qualified per-file accounting
//! without loading a model. A layout also sums the GPU-resident bytes of
//! each block and of the output layer, and lists the blocks that hold KV
//! cache: what a layer split across several GPUs places on each device.
//! A `blk.<n>.` tensor at or past the header's block count is refused as an
//! invalid header: llama.cpp's loader creates tensors for the declared
//! blocks only and refuses a file with any other, so such a file never
//! loads, and its bytes belong to no block, the output layer or the
//! prediction blocks.

use quip_models::catalog::LLAMA_CPP_CANDIDATE_REVISION;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
    fs::File,
    io::{self, BufReader, Read},
    path::Path,
};

#[cfg(test)]
pub(crate) mod writer;

#[cfg(test)]
mod tests;

const MAGIC: [u8; 4] = *b"GGUF";
const DEFAULT_ALIGNMENT: u64 = 32;
const MAX_DIMS: u32 = 4;
/// `GGML_MAX_NAME`: tensor names are shorter than this.
const MAX_NAME: usize = 64;
/// Metadata keys and the architecture name are shorter than this. llama.cpp
/// sets no bound below 1 GiB; real keys are under 64 bytes.
const MAX_KEY_BYTES: usize = 256;

/// A ggml tensor type, numbered as in `ggml.h` at the pinned llama.cpp
/// revision. Retired numbers (4, 5, 31 to 33 and 36 to 38) are not types:
/// llama.cpp refuses files that use them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GgmlType {
    F32,
    F16,
    Q4_0,
    Q4_1,
    Q5_0,
    Q5_1,
    Q8_0,
    Q8_1,
    Q2K,
    Q3K,
    Q4K,
    Q5K,
    Q6K,
    Q8K,
    Iq2Xxs,
    Iq2Xs,
    Iq3Xxs,
    Iq1S,
    Iq4Nl,
    Iq3S,
    Iq2S,
    Iq4Xs,
    I8,
    I16,
    I32,
    I64,
    F64,
    Iq1M,
    Bf16,
    Tq1_0,
    Tq2_0,
    Mxfp4,
    Nvfp4,
    Q1_0,
    Q2_0,
    F8E4m3,
}

/// Type number, ggml name, elements per block, bytes per block.
const TYPES: [(GgmlType, u32, &str, u64, u64); 36] = [
    (GgmlType::F32, 0, "f32", 1, 4),
    (GgmlType::F16, 1, "f16", 1, 2),
    (GgmlType::Q4_0, 2, "q4_0", 32, 18),
    (GgmlType::Q4_1, 3, "q4_1", 32, 20),
    (GgmlType::Q5_0, 6, "q5_0", 32, 22),
    (GgmlType::Q5_1, 7, "q5_1", 32, 24),
    (GgmlType::Q8_0, 8, "q8_0", 32, 34),
    (GgmlType::Q8_1, 9, "q8_1", 32, 36),
    (GgmlType::Q2K, 10, "q2_K", 256, 84),
    (GgmlType::Q3K, 11, "q3_K", 256, 110),
    (GgmlType::Q4K, 12, "q4_K", 256, 144),
    (GgmlType::Q5K, 13, "q5_K", 256, 176),
    (GgmlType::Q6K, 14, "q6_K", 256, 210),
    (GgmlType::Q8K, 15, "q8_K", 256, 292),
    (GgmlType::Iq2Xxs, 16, "iq2_xxs", 256, 66),
    (GgmlType::Iq2Xs, 17, "iq2_xs", 256, 74),
    (GgmlType::Iq3Xxs, 18, "iq3_xxs", 256, 98),
    (GgmlType::Iq1S, 19, "iq1_s", 256, 50),
    (GgmlType::Iq4Nl, 20, "iq4_nl", 32, 18),
    (GgmlType::Iq3S, 21, "iq3_s", 256, 110),
    (GgmlType::Iq2S, 22, "iq2_s", 256, 82),
    (GgmlType::Iq4Xs, 23, "iq4_xs", 256, 136),
    (GgmlType::I8, 24, "i8", 1, 1),
    (GgmlType::I16, 25, "i16", 1, 2),
    (GgmlType::I32, 26, "i32", 1, 4),
    (GgmlType::I64, 27, "i64", 1, 8),
    (GgmlType::F64, 28, "f64", 1, 8),
    (GgmlType::Iq1M, 29, "iq1_m", 256, 56),
    (GgmlType::Bf16, 30, "bf16", 1, 2),
    (GgmlType::Tq1_0, 34, "tq1_0", 256, 54),
    (GgmlType::Tq2_0, 35, "tq2_0", 256, 66),
    (GgmlType::Mxfp4, 39, "mxfp4", 32, 17),
    (GgmlType::Nvfp4, 40, "nvfp4", 64, 36),
    (GgmlType::Q1_0, 41, "q1_0", 128, 18),
    (GgmlType::Q2_0, 42, "q2_0", 64, 18),
    (GgmlType::F8E4m3, 43, "f8_e4m3", 1, 1),
];

impl GgmlType {
    /// Every type the pinned llama.cpp revision reads, in number order.
    pub const ALL: [GgmlType; 36] = {
        let mut all = [GgmlType::F32; 36];
        let mut index = 0;
        while index < TYPES.len() {
            all[index] = TYPES[index].0;
            index += 1;
        }
        all
    };

    fn entry(self) -> &'static (GgmlType, u32, &'static str, u64, u64) {
        TYPES
            .iter()
            .find(|entry| entry.0 == self)
            .expect("every type is in the table")
    }

    /// The type with number `id`, if llama.cpp at the pin reads it.
    pub fn from_id(id: u32) -> Option<Self> {
        TYPES
            .iter()
            .find(|entry| entry.1 == id)
            .map(|entry| entry.0)
    }

    pub fn id(self) -> u32 {
        self.entry().1
    }

    /// ggml's name, such as `q4_K`.
    pub fn name(self) -> &'static str {
        self.entry().2
    }

    /// The type with ggml name `name`.
    pub fn from_name(name: &str) -> Option<Self> {
        TYPES
            .iter()
            .find(|entry| entry.2 == name)
            .map(|entry| entry.0)
    }

    /// Elements per quantization block.
    pub fn block_elements(self) -> u64 {
        self.entry().3
    }

    /// Bytes per quantization block.
    pub fn block_bytes(self) -> u64 {
        self.entry().4
    }
}

impl fmt::Display for GgmlType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// Which tensors the pinned llama.cpp build keeps in host memory with full
/// offload (`--n-gpu-layers` past the last layer). Everything else goes to
/// the GPU, including the output head and any multi-token prediction block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlacementRules {
    /// The llama.cpp revision whose loader the rules describe.
    pub backend_revision: &'static str,
    /// Tensors the loader assigns to the input layer, whose buffers are
    /// always host memory. These are the two input-layer tensors in the
    /// catalog's files, verified on the RTX 4090 qualification host; a
    /// vision projector has none.
    pub host_tensors: &'static [&'static str],
}

/// The placement of the pinned llama.cpp build (b13085).
pub const LLAMA_CPP_PLACEMENT: PlacementRules = PlacementRules {
    backend_revision: LLAMA_CPP_CANDIDATE_REVISION,
    host_tensors: &["token_embd.weight", "per_layer_token_embd.weight"],
};

impl PlacementRules {
    pub fn is_host_side(&self, tensor: &str) -> bool {
        self.host_tensors.contains(&tensor)
    }
}

/// Bounds on a header read. A header that needs more fails with
/// [`GgufError::HeaderTooLarge`] or [`GgufError::TooMany`] before the excess
/// is read or allocated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeaderLimits {
    /// Bytes from the start of the file to the end of the tensor table.
    pub max_header_bytes: u64,
    pub max_tensors: u64,
    pub max_metadata_entries: u64,
}

impl HeaderLimits {
    /// Six times the 10.5 MiB header of the catalog's weights, most of it the
    /// tokenizer, and fifty times their tensor and metadata counts.
    pub const DEFAULT: Self = Self {
        max_header_bytes: 64 << 20,
        max_tensors: 1 << 16,
        max_metadata_entries: 1 << 12,
    };
}

impl Default for HeaderLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Why a header could not be read.
#[derive(Debug, thiserror::Error)]
pub enum GgufError {
    #[error("read the GGUF file: {0}")]
    Io(#[from] io::Error),
    #[error("the file is not a GGUF file")]
    NotGguf,
    #[error("GGUF version {0} is not supported; llama.cpp reads versions 2 and 3")]
    UnsupportedVersion(u32),
    #[error("the GGUF header is truncated: it needs {needed} bytes and the file has {file_len}")]
    Truncated { needed: u64, file_len: u64 },
    #[error("the GGUF header is larger than the {limit}-byte limit")]
    HeaderTooLarge { limit: u64 },
    #[error("the GGUF header declares {count} {what}, more than the limit of {limit}")]
    TooMany {
        what: &'static str,
        count: u64,
        limit: u64,
    },
    #[error("the GGUF header is invalid: {0}")]
    Invalid(String),
}

fn invalid(message: impl Into<String>) -> GgufError {
    GgufError::Invalid(message.into())
}

/// The header facts of one GGUF file, and its tensor bytes by placement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GgufLayout {
    pub version: u32,
    /// `general.architecture`, such as `qwen4exp` or `clip`.
    pub architecture: Option<String>,
    /// `<architecture>.block_count`, including any multi-token prediction
    /// blocks.
    pub block_count: Option<u64>,
    /// `<architecture>.nextn_predict_layers`: how many of the last blocks
    /// are multi-token prediction blocks. Zero when absent.
    pub nextn_predict_layers: u64,
    pub alignment: u64,
    /// Where tensor data starts: the header's length, padded to the
    /// alignment.
    pub data_offset: u64,
    pub tensor_count: u64,
    /// Every tensor's bytes, without padding.
    pub tensor_bytes: u64,
    /// Tensor bytes the rules place on the GPU.
    pub gpu_resident_bytes: u64,
    /// The part of `gpu_resident_bytes` in multi-token prediction blocks.
    pub mtp_bytes: u64,
    /// GPU-resident bytes of each block, `blk.0` to the last of
    /// `block_count`, the multi-token prediction blocks included. Empty
    /// without a block count.
    pub block_bytes: Vec<u64>,
    /// The blocks whose KV cache grows with context. Excludes unused
    /// prediction layers, recurrent layers and fixed sliding windows.
    pub attention_blocks: Vec<u32>,
    /// GPU-resident bytes outside the blocks: the output layer, which the
    /// pinned build places on the last device of a layer split. For a file
    /// without a block count, such as a vision projector, every
    /// GPU-resident byte. With `block_bytes` it sums to
    /// `gpu_resident_bytes`.
    pub output_bytes: u64,
    /// Host-side tensors and their bytes, in file order.
    pub host_tensors: Vec<(String, u64)>,
    /// Tensor bytes by type.
    pub type_bytes: BTreeMap<GgmlType, u64>,
}

impl GgufLayout {
    /// Read the header of the GGUF file at `path`.
    pub fn read_file(
        path: &Path,
        rules: &PlacementRules,
        limits: &HeaderLimits,
    ) -> Result<Self, GgufError> {
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        Self::read(BufReader::new(file), file_len, rules, limits)
    }

    /// Read a GGUF header from `reader`, positioned at the start of a file
    /// of `file_len` bytes. Reads at most `limits.max_header_bytes`.
    pub fn read(
        reader: impl Read,
        file_len: u64,
        rules: &PlacementRules,
        limits: &HeaderLimits,
    ) -> Result<Self, GgufError> {
        let mut header = Header {
            reader,
            position: 0,
            file_len,
            limit: limits.max_header_bytes,
        };
        let mut magic = [0; 4];
        header.read_exact(&mut magic)?;
        if magic != MAGIC {
            return Err(GgufError::NotGguf);
        }
        let version = header.u32()?;
        // A big-endian file reads as a version whose low half is zero.
        if !(2..=3).contains(&version) {
            return Err(GgufError::UnsupportedVersion(version));
        }
        let tensor_count = header.count("tensors", limits.max_tensors)?;
        let entry_count = header.count("metadata entries", limits.max_metadata_entries)?;

        let metadata = header.metadata(entry_count)?;
        let tensors = header.tensors(tensor_count)?;
        let alignment = metadata.alignment;
        let data_offset = if tensor_count == 0 {
            header.position
        } else {
            pad(header.position, alignment)
                .ok_or_else(|| invalid("the data section offset overflows"))?
        };

        let block_count = metadata.integer(".block_count");
        // Every block of a file llama.cpp loads has a tensor, so a count
        // above the tensor limit cannot describe one; refusing it bounds
        // the per-block table.
        if let Some(count) = block_count.filter(|count| *count > limits.max_tensors) {
            return Err(GgufError::TooMany {
                what: "blocks",
                count,
                limit: limits.max_tensors,
            });
        }
        let nextn_predict_layers = metadata.integer(".nextn_predict_layers").unwrap_or(0);
        let first_mtp_block = block_count
            .filter(|_| nextn_predict_layers > 0)
            .map(|blocks| blocks.saturating_sub(nextn_predict_layers));
        let allocated_blocks = first_mtp_block.or(block_count).unwrap_or(0);

        let mut layout = Self {
            version,
            architecture: metadata.architecture,
            block_count,
            nextn_predict_layers,
            alignment,
            data_offset,
            tensor_count,
            tensor_bytes: 0,
            gpu_resident_bytes: 0,
            mtp_bytes: 0,
            block_bytes: vec![0; block_count.unwrap_or(0) as usize],
            attention_blocks: Vec::new(),
            output_bytes: 0,
            host_tensors: Vec::new(),
            type_bytes: BTreeMap::new(),
        };
        let mut attention = BTreeSet::new();
        let mut expected_offset = 0_u64;
        for tensor in tensors {
            if tensor.offset != expected_offset {
                return Err(invalid(format!(
                    "tensor {} has offset {}, expected {expected_offset}",
                    tensor.name, tensor.offset
                )));
            }
            let end = data_offset
                .checked_add(tensor.offset)
                .and_then(|start| start.checked_add(tensor.bytes))
                .ok_or_else(|| invalid(format!("tensor {} ends past 2^64", tensor.name)))?;
            if end > file_len {
                return Err(invalid(format!(
                    "tensor {} ends at byte {end}, past the end of the {file_len}-byte file",
                    tensor.name
                )));
            }
            expected_offset = pad(tensor.offset + tensor.bytes, alignment)
                .ok_or_else(|| invalid(format!("tensor {} overflows its padding", tensor.name)))?;
            let block = block_tensor(&tensor.name);
            if let Some((index, _)) = block
                && let Some(count) = block_count
                && index >= count
            {
                return Err(invalid(format!(
                    "tensor {} is in block {index}, but the header declares {count} blocks",
                    tensor.name
                )));
            }

            layout.tensor_bytes += tensor.bytes;
            *layout.type_bytes.entry(tensor.ggml_type).or_default() += tensor.bytes;
            if rules.is_host_side(&tensor.name) {
                layout.host_tensors.push((tensor.name, tensor.bytes));
                continue;
            }
            layout.gpu_resident_bytes += tensor.bytes;
            // Without a block count no tensor belongs to a block.
            let block = block.filter(|_| block_count.is_some());
            let Some((block, rest)) = block else {
                layout.output_bytes += tensor.bytes;
                continue;
            };
            layout.block_bytes[block as usize] += tensor.bytes;
            if first_mtp_block.is_some_and(|first| block >= first) {
                layout.mtp_bytes += tensor.bytes;
            }
            // Nano recurrent blocks also have attn_k, but only the sparse
            // attention blocks have an indexer. Muse bounds the local caches.
            let grows = match layout.architecture.as_deref() {
                Some(quip_models::catalog::NANO_GGUF_ARCHITECTURE) => {
                    rest.starts_with("indexer.attn_k.")
                }
                Some(quip_models::catalog::MUSE_GGUF_ARCHITECTURE) => {
                    rest.starts_with("attn_k.")
                        && metadata.muse_sliding.get(block as usize) != Some(&1)
                }
                _ => rest.starts_with("attn_k."),
            };
            if block < allocated_blocks && grows {
                attention.insert(block as u32);
            }
        }
        layout.attention_blocks = attention.into_iter().collect();
        Ok(layout)
    }

    /// Tensor bytes the rules keep in host memory.
    pub fn host_resident_bytes(&self) -> u64 {
        self.tensor_bytes - self.gpu_resident_bytes
    }

    /// GPU-resident bytes without the multi-token prediction blocks.
    pub fn gpu_resident_without_mtp(&self) -> u64 {
        self.gpu_resident_bytes - self.mtp_bytes
    }
}

/// The block number of a `blk.<n>.` tensor of the language model, and the
/// rest of its name, such as `attn_k.weight`.
fn block_tensor(name: &str) -> Option<(u64, &str)> {
    let rest = name.strip_prefix("blk.")?;
    let (digits, rest) = rest.split_once('.')?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((digits.parse().ok()?, rest))
}

fn pad(value: u64, alignment: u64) -> Option<u64> {
    value
        .checked_add(alignment - 1)
        .map(|padded| padded & !(alignment - 1))
}

struct TensorEntry {
    name: String,
    ggml_type: GgmlType,
    bytes: u64,
    offset: u64,
}

#[derive(Default)]
struct Metadata {
    architecture: Option<String>,
    alignment: u64,
    /// Unsigned values of keys ending in `.block_count` or
    /// `.nextn_predict_layers`, which are read for the architecture once all
    /// entries are known.
    integers: HashMap<String, u64>,
    muse_sliding: Vec<u8>,
}

impl Metadata {
    fn integer(&self, suffix: &str) -> Option<u64> {
        let architecture = self.architecture.as_deref()?;
        self.integers
            .get(&format!("{architecture}{suffix}"))
            .copied()
    }
}

/// GGUF metadata value types.
const TYPE_UINT8: u32 = 0;
const TYPE_INT8: u32 = 1;
const TYPE_UINT16: u32 = 2;
const TYPE_INT16: u32 = 3;
const TYPE_UINT32: u32 = 4;
const TYPE_INT32: u32 = 5;
const TYPE_FLOAT32: u32 = 6;
const TYPE_BOOL: u32 = 7;
const TYPE_STRING: u32 = 8;
const TYPE_ARRAY: u32 = 9;
const TYPE_UINT64: u32 = 10;
const TYPE_INT64: u32 = 11;
const TYPE_FLOAT64: u32 = 12;

fn scalar_bytes(value_type: u32) -> Option<u64> {
    match value_type {
        TYPE_UINT8 | TYPE_INT8 | TYPE_BOOL => Some(1),
        TYPE_UINT16 | TYPE_INT16 => Some(2),
        TYPE_UINT32 | TYPE_INT32 | TYPE_FLOAT32 => Some(4),
        TYPE_UINT64 | TYPE_INT64 | TYPE_FLOAT64 => Some(8),
        _ => None,
    }
}

/// A bounded little-endian reader over the start of a file.
struct Header<R> {
    reader: R,
    position: u64,
    file_len: u64,
    limit: u64,
}

impl<R: Read> Header<R> {
    /// Admit `bytes` more: within the file, then within the limit.
    fn admit(&self, bytes: u64) -> Result<(), GgufError> {
        let needed = self
            .position
            .checked_add(bytes)
            .ok_or_else(|| invalid("a length overflows"))?;
        if needed > self.file_len {
            return Err(GgufError::Truncated {
                needed,
                file_len: self.file_len,
            });
        }
        if needed > self.limit {
            return Err(GgufError::HeaderTooLarge { limit: self.limit });
        }
        Ok(())
    }

    fn read_exact(&mut self, buffer: &mut [u8]) -> Result<(), GgufError> {
        self.admit(buffer.len() as u64)?;
        self.reader.read_exact(buffer).map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                GgufError::Truncated {
                    needed: self.position + buffer.len() as u64,
                    file_len: self.file_len,
                }
            } else {
                GgufError::Io(error)
            }
        })?;
        self.position += buffer.len() as u64;
        Ok(())
    }

    fn skip(&mut self, bytes: u64) -> Result<(), GgufError> {
        self.admit(bytes)?;
        let copied = io::copy(&mut (&mut self.reader).take(bytes), &mut io::sink())?;
        if copied != bytes {
            return Err(GgufError::Truncated {
                needed: self.position + bytes,
                file_len: self.file_len,
            });
        }
        self.position += bytes;
        Ok(())
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], GgufError> {
        let mut bytes = [0; N];
        self.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    fn u32(&mut self) -> Result<u32, GgufError> {
        self.array().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Result<u64, GgufError> {
        self.array().map(u64::from_le_bytes)
    }

    /// A signed 64-bit count, which must be in `0..=limit`.
    fn count(&mut self, what: &'static str, limit: u64) -> Result<u64, GgufError> {
        let count = i64::from_le_bytes(self.array()?);
        let count = u64::try_from(count)
            .map_err(|_| invalid(format!("the number of {what} is negative")))?;
        if count > limit {
            return Err(GgufError::TooMany { what, count, limit });
        }
        Ok(count)
    }

    /// A length-prefixed string, read when shorter than `keep` bytes and
    /// skipped otherwise.
    fn string(&mut self, keep: usize) -> Result<Option<String>, GgufError> {
        let length = self.u64()?;
        if length >= keep as u64 {
            self.skip(length)?;
            return Ok(None);
        }
        let mut bytes = vec![0; length as usize];
        self.read_exact(&mut bytes)?;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| invalid("a string is not UTF-8"))
    }

    fn metadata(&mut self, count: u64) -> Result<Metadata, GgufError> {
        let mut metadata = Metadata {
            alignment: DEFAULT_ALIGNMENT,
            ..Metadata::default()
        };
        let mut keys = HashSet::new();
        for index in 0..count {
            // Keys are short; one past any limit a reader needs is invalid.
            let key = self
                .string(MAX_KEY_BYTES)?
                .ok_or_else(|| invalid(format!("metadata key {index} is too long")))?;
            if key.is_empty() || key.contains('\0') {
                return Err(invalid(format!(
                    "metadata key {index} is empty or has a NUL"
                )));
            }
            if !keys.insert(key.clone()) {
                return Err(invalid(format!("duplicate metadata key {key}")));
            }
            let value_type = self.u32()?;
            match value_type {
                TYPE_STRING if key == "general.architecture" => {
                    let architecture = self
                        .string(MAX_KEY_BYTES)?
                        .ok_or_else(|| invalid("general.architecture is too long"))?;
                    metadata.architecture = Some(architecture);
                }
                TYPE_STRING => {
                    let length = self.u64()?;
                    self.skip(length)?;
                }
                TYPE_ARRAY if key == "muse-glimmer.attention.sliding_window_pattern" => {
                    let element = self.u32()?;
                    let length = self.u64()?;
                    if element != TYPE_BOOL || length > HeaderLimits::DEFAULT.max_tensors {
                        return Err(invalid("invalid Muse sliding window pattern"));
                    }
                    self.admit(length)?;
                    metadata.muse_sliding.resize(length as usize, 0);
                    self.read_exact(&mut metadata.muse_sliding)?;
                }
                TYPE_ARRAY => self.skip_array(&key)?,
                _ => {
                    let bytes = scalar_bytes(value_type).ok_or_else(|| {
                        invalid(format!("key {key} has unknown value type {value_type}"))
                    })?;
                    let value = self.scalar(value_type, bytes)?;
                    if key == "general.alignment" {
                        if value_type != TYPE_UINT32 {
                            return Err(invalid("general.alignment is not a UINT32"));
                        }
                        let alignment = value.unwrap_or(0);
                        if alignment == 0 || !alignment.is_power_of_two() {
                            return Err(invalid(format!(
                                "alignment {alignment} is not a power of two"
                            )));
                        }
                        metadata.alignment = alignment;
                    } else if (key.ends_with(".block_count")
                        || key.ends_with(".nextn_predict_layers"))
                        && let Some(value) = value
                    {
                        metadata.integers.insert(key, value);
                    }
                }
            }
        }
        Ok(metadata)
    }

    /// A scalar's value as an unsigned integer, `None` for a float, boolean
    /// or negative value.
    fn scalar(&mut self, value_type: u32, bytes: u64) -> Result<Option<u64>, GgufError> {
        let mut buffer = [0; 8];
        self.read_exact(&mut buffer[..bytes as usize])?;
        let unsigned = u64::from_le_bytes(buffer);
        let signed = |bits: u32| {
            let shift = 64 - bits;
            ((unsigned << shift) as i64) >> shift
        };
        Ok(match value_type {
            TYPE_UINT8 | TYPE_UINT16 | TYPE_UINT32 | TYPE_UINT64 => Some(unsigned),
            TYPE_INT8 => u64::try_from(signed(8)).ok(),
            TYPE_INT16 => u64::try_from(signed(16)).ok(),
            TYPE_INT32 => u64::try_from(signed(32)).ok(),
            TYPE_INT64 => u64::try_from(signed(64)).ok(),
            _ => None,
        })
    }

    fn skip_array(&mut self, key: &str) -> Result<(), GgufError> {
        let element_type = self.u32()?;
        let length = self.u64()?;
        match element_type {
            TYPE_STRING => {
                // Each element has at least its 8-byte length.
                self.admit(length.saturating_mul(8))?;
                for _ in 0..length {
                    let element = self.u64()?;
                    self.skip(element)?;
                }
                Ok(())
            }
            TYPE_ARRAY => Err(invalid(format!("key {key} holds nested arrays"))),
            _ => {
                let bytes = scalar_bytes(element_type).ok_or_else(|| {
                    invalid(format!(
                        "key {key} has arrays of unknown type {element_type}"
                    ))
                })?;
                self.skip(
                    length
                        .checked_mul(bytes)
                        .ok_or_else(|| invalid(format!("array {key} overflows")))?,
                )
            }
        }
    }

    fn tensors(&mut self, count: u64) -> Result<Vec<TensorEntry>, GgufError> {
        // Each entry has at least a name length, a dimension count, a type
        // and an offset: 24 bytes.
        self.admit(count.saturating_mul(24))?;
        let mut names = HashSet::new();
        let mut tensors = Vec::with_capacity(count as usize);
        for index in 0..count {
            let name = self
                .string(MAX_NAME)?
                .ok_or_else(|| invalid(format!("tensor {index}'s name is too long")))?;
            if name.contains('\0') {
                return Err(invalid(format!("tensor {index}'s name has a NUL")));
            }
            if !names.insert(name.clone()) {
                return Err(invalid(format!("duplicate tensor name {name}")));
            }
            let dimensions = self.u32()?;
            if dimensions > MAX_DIMS {
                return Err(invalid(format!(
                    "tensor {name} has {dimensions} dimensions; at most {MAX_DIMS} are allowed"
                )));
            }
            let mut shape = [1_u64; MAX_DIMS as usize];
            for extent in shape.iter_mut().take(dimensions as usize) {
                let value = i64::from_le_bytes(self.array()?);
                *extent = u64::try_from(value)
                    .map_err(|_| invalid(format!("tensor {name} has a negative dimension")))?;
            }
            let elements = shape
                .iter()
                .try_fold(1_u64, |product, extent| {
                    product
                        .checked_mul(*extent)
                        .filter(|product| *product <= i64::MAX as u64)
                })
                .ok_or_else(|| invalid(format!("tensor {name}'s element count overflows")))?;
            let type_id = self.u32()?;
            let ggml_type = GgmlType::from_id(type_id).ok_or_else(|| {
                invalid(format!(
                    "tensor {name} has unknown or retired type {type_id}"
                ))
            })?;
            if shape[0] % ggml_type.block_elements() != 0 {
                return Err(invalid(format!(
                    "tensor {name}'s rows of {} elements are not whole {} blocks of {}",
                    shape[0],
                    ggml_type,
                    ggml_type.block_elements()
                )));
            }
            let bytes = (elements / ggml_type.block_elements())
                .checked_mul(ggml_type.block_bytes())
                .ok_or_else(|| invalid(format!("tensor {name}'s size overflows")))?;
            let offset = self.u64()?;
            tensors.push(TensorEntry {
                name,
                ggml_type,
                bytes,
                offset,
            });
        }
        Ok(tensors)
    }
}
