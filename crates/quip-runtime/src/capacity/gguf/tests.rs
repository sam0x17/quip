use super::{
    writer::{GgufFile, Value, from_summary, write_string},
    *,
};
use quip_models::catalog::{MODEL_CATALOG, TierFileRole, linux_ladder};
use std::io::Cursor;

const Q3_K_M: &str = include_str!("golden/q3_k_m.txt");
const Q4_K_M: &str = include_str!("golden/q4_k_m.txt");
const PROJECTOR: &str = include_str!("golden/mmproj_f16.txt");

fn read(file: &GgufFile) -> Result<GgufLayout, GgufError> {
    read_with(file, &HeaderLimits::DEFAULT)
}

fn read_with(file: &GgufFile, limits: &HeaderLimits) -> Result<GgufLayout, GgufError> {
    GgufLayout::read(
        Cursor::new(file.header()),
        file.file_len(),
        &LLAMA_CPP_PLACEMENT,
        limits,
    )
}

fn read_bytes(bytes: &[u8], file_len: u64) -> Result<GgufLayout, GgufError> {
    GgufLayout::read(
        Cursor::new(bytes),
        file_len,
        &LLAMA_CPP_PLACEMENT,
        &HeaderLimits::DEFAULT,
    )
}

fn golden(summary: &str) -> GgufLayout {
    let (file, facts) = from_summary(summary);
    assert_eq!(file.tensors.len() as u64, facts.tensors);
    assert!(file.file_len() <= facts.file_bytes);
    GgufLayout::read(
        Cursor::new(file.header()),
        facts.file_bytes,
        &LLAMA_CPP_PLACEMENT,
        &HeaderLimits::DEFAULT,
    )
    .unwrap()
}

fn mib(bytes: u64) -> f64 {
    (bytes as f64 / 1_048_576.0 * 10.0).round() / 10.0
}

fn invalid_message(result: Result<GgufLayout, GgufError>) -> String {
    match result {
        Err(GgufError::Invalid(message)) => message,
        other => panic!("expected an invalid header, got {other:?}"),
    }
}

/// A one-tensor file of `ggml_type` whose rows are three blocks long.
fn single(ggml_type: GgmlType) -> GgufFile {
    GgufFile::new()
        .with("general.architecture", Value::Str("test".into()))
        .tensor(
            "blk.0.weight",
            ggml_type,
            &[ggml_type.block_elements() * 3, 5],
        )
}

#[test]
fn golden_headers_reproduce_the_qualified_accounting() {
    let q3 = golden(Q3_K_M);
    assert_eq!(q3.version, 3);
    assert_eq!(q3.architecture.as_deref(), Some("qwen4exp"));
    assert_eq!(q3.block_count, Some(41));
    assert_eq!(q3.nextn_predict_layers, 1);
    assert_eq!(q3.alignment, 32);
    assert_eq!(q3.tensor_count, 912);
    assert_eq!(q3.tensor_bytes, 29_704_740_352);
    assert_eq!(q3.gpu_resident_bytes, 17_644_137_984);
    assert_eq!(mib(q3.gpu_resident_bytes), 16_826.8);
    assert_eq!(q3.mtp_bytes, 486_792_192);
    assert_eq!(mib(q3.mtp_bytes), 464.2);
    assert_eq!(q3.gpu_resident_without_mtp(), 17_157_345_792);
    let hosts: Vec<&str> = q3
        .host_tensors
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(hosts, ["per_layer_token_embd.weight", "token_embd.weight"]);
    // The 10,986.6 MiB PLE table and the 515.3 MiB token embedding.
    assert_eq!(mib(q3.host_tensors[0].1), 10_986.6);
    assert_eq!(mib(q3.host_tensors[1].1), 515.3);
    assert_eq!(q3.host_resident_bytes(), 12_060_602_368);
    let types: Vec<&str> = q3.type_bytes.keys().map(|ty| ty.name()).collect();
    assert_eq!(
        types,
        [
            "f32", "f16", "q4_0", "q8_0", "q3_K", "q4_K", "q5_K", "q6_K", "bf16"
        ]
    );

    // Per block: blk.0 to blk.39, then the prediction block blk.40.
    assert_eq!(q3.block_bytes.len(), 41);
    assert_eq!(
        q3.block_bytes[..10],
        [
            501_691_136,
            490_582_784,
            468_136_704,
            496_974_848,
            432_485_120,
            432_485_120,
            432_485_120,
            496_974_848,
            432_485_120,
            432_485_120
        ]
    );
    for (block, bytes) in q3.block_bytes.iter().enumerate().skip(10).take(30) {
        let expected = match block {
            31 | 35 => 427_768_832,
            39 => 599_735_296,
            block if block % 4 == 3 => 388_054_016,
            _ => 390_738_688,
        };
        assert_eq!(*bytes, expected, "blk.{block}");
    }
    assert_eq!(q3.block_bytes[40], q3.mtp_bytes);
    assert_eq!(q3.attention_blocks, [3, 7, 11, 15, 19, 23, 27, 31, 35, 39]);
    // The output layer: output.weight and the hyper-connection head.
    assert_eq!(q3.output_bytes, 548_765_696);
    assert_eq!(mib(q3.output_bytes), 523.3);
    assert_eq!(
        q3.block_bytes[..40].iter().sum::<u64>() + q3.output_bytes,
        q3.gpu_resident_without_mtp()
    );

    let q4 = golden(Q4_K_M);
    assert_eq!(q4.gpu_resident_bytes, 22_676_516_352);
    assert_eq!(mib(q4.gpu_resident_bytes), 21_626.0);
    assert_eq!(q4.mtp_bytes, 486_792_192);
    assert_eq!(q4.tensor_count, 912);
    assert!(
        q4.type_bytes.contains_key(&GgmlType::Q5_0),
        "a Q5_0 PLE table"
    );

    assert_eq!(q4.block_bytes.len(), 41);
    assert_eq!(q4.block_bytes[40], q4.mtp_bytes);
    assert_eq!(q4.attention_blocks, q3.attention_blocks);
    assert_eq!(q4.output_bytes, q3.output_bytes);
    assert_eq!(
        q4.block_bytes.iter().sum::<u64>() + q4.output_bytes,
        q4.gpu_resident_bytes
    );

    let projector = golden(PROJECTOR);
    assert_eq!(projector.architecture.as_deref(), Some("clip"));
    assert_eq!(projector.block_count, None);
    assert!(projector.block_bytes.is_empty() && projector.attention_blocks.is_empty());
    assert_eq!(projector.output_bytes, projector.gpu_resident_bytes);
    assert_eq!(projector.tensor_count, 334);
    assert_eq!(projector.gpu_resident_bytes, 899_263_424);
    assert_eq!(mib(projector.gpu_resident_bytes), 857.6);
    assert_eq!(projector.host_resident_bytes(), 0);
    assert_eq!(projector.mtp_bytes, 0);

    // The catalog's pinned facts are these layouts, for both Qwen4 variants.
    for entry in MODEL_CATALOG
        .iter()
        .filter(|entry| entry.family == quip_models::catalog::QWEN4_FAMILY)
    {
        for tier in linux_ladder(entry) {
            let layout = match tier.id {
                "Q3_K_M" => &q3,
                "Q4_K_M" => &q4,
                other => panic!("no golden header for {other}"),
            };
            let weights = tier.file(TierFileRole::Weights).unwrap();
            assert_eq!(weights.gpu_resident_bytes, Some(layout.gpu_resident_bytes));
            assert_eq!(weights.mtp_bytes, layout.mtp_bytes);
            // The layer layout a split plans from, recomputed from the
            // header.
            let pinned = weights.layer_layout.unwrap();
            assert_eq!(pinned.block_bytes, layout.block_bytes);
            assert_eq!(
                u64::from(pinned.allocated_blocks),
                layout.block_count.unwrap() - layout.nextn_predict_layers
            );
            assert_eq!(pinned.attention_blocks, layout.attention_blocks);
            assert_eq!(pinned.output_bytes, layout.output_bytes);
            assert_eq!(pinned.allocated_bytes(), layout.gpu_resident_without_mtp());
            let projector_file = tier.file(TierFileRole::Projector).unwrap();
            assert_eq!(
                projector_file.gpu_resident_bytes,
                Some(projector.gpu_resident_bytes)
            );
            assert_eq!(projector_file.layer_layout, None);
        }
    }
}

#[test]
fn every_ggml_type_sizes_whole_blocks_from_the_pinned_table() {
    // Block sizes from the static_asserts of ggml-common.h at the pin, with
    // QK_K = 256, a ggml_half of 2 bytes and K_SCALE_SIZE = 12.
    const K: u64 = 256;
    let expected: [(&str, u32, u64, u64); 36] = [
        ("f32", 0, 1, 4),
        ("f16", 1, 1, 2),
        ("q4_0", 2, 32, 2 + 32 / 2),
        ("q4_1", 3, 32, 2 * 2 + 32 / 2),
        ("q5_0", 6, 32, 2 + 4 + 32 / 2),
        ("q5_1", 7, 32, 2 * 2 + 4 + 32 / 2),
        ("q8_0", 8, 32, 2 + 32),
        ("q8_1", 9, 32, 2 * 2 + 32),
        ("q2_K", 10, K, 2 * 2 + K / 16 + K / 4),
        ("q3_K", 11, K, 2 + K / 4 + K / 8 + 12),
        ("q4_K", 12, K, 2 * 2 + 12 + K / 2),
        ("q5_K", 13, K, 2 * 2 + 12 + K / 2 + K / 8),
        ("q6_K", 14, K, 2 + K / 16 + 3 * K / 4),
        ("q8_K", 15, K, 4 + K + K / 16 * 2),
        ("iq2_xxs", 16, K, 2 + K / 8 * 2),
        ("iq2_xs", 17, K, 2 + K / 8 * 2 + K / 32),
        ("iq3_xxs", 18, K, 2 + 3 * (K / 8)),
        ("iq1_s", 19, K, 2 + K / 8 + K / 16),
        ("iq4_nl", 20, 32, 2 + 32 / 2),
        ("iq3_s", 21, K, 2 + 13 * (K / 32) + K / 64),
        ("iq2_s", 22, K, 2 + K / 4 + K / 16),
        ("iq4_xs", 23, K, 2 + 2 + K / 64 + K / 2),
        ("i8", 24, 1, 1),
        ("i16", 25, 1, 2),
        ("i32", 26, 1, 4),
        ("i64", 27, 1, 8),
        ("f64", 28, 1, 8),
        ("iq1_m", 29, K, K / 8 + K / 16 + K / 32),
        ("bf16", 30, 1, 2),
        ("tq1_0", 34, K, 2 + K / 64 + (K - 4 * K / 64) / 5),
        ("tq2_0", 35, K, 2 + K / 4),
        ("mxfp4", 39, 32, 1 + 32 / 2),
        ("nvfp4", 40, 64, 64 / 16 + 64 / 2),
        ("q1_0", 41, 128, 2 + 128 / 8),
        ("q2_0", 42, 64, 2 + 64 / 4),
        ("f8_e4m3", 43, 1, 1),
    ];
    assert_eq!(GgmlType::ALL.len(), expected.len());
    for (ggml_type, (name, id, elements, bytes)) in GgmlType::ALL.into_iter().zip(expected) {
        assert_eq!(
            (
                ggml_type.name(),
                ggml_type.id(),
                ggml_type.block_elements(),
                ggml_type.block_bytes()
            ),
            (name, id, elements, bytes)
        );
        assert_eq!(GgmlType::from_id(id), Some(ggml_type));
        assert_eq!(GgmlType::from_name(name), Some(ggml_type));
        assert_eq!(ggml_type.to_string(), name);

        // A synthetic file of each type, followed by a 7-byte tensor whose
        // offset is padded past it.
        let next = if ggml_type == GgmlType::I8 {
            GgmlType::F8E4m3
        } else {
            GgmlType::I8
        };
        let file = single(ggml_type).tensor("blk.0.norm", next, &[7]);
        let layout = read(&file).unwrap();
        assert_eq!(layout.tensor_bytes, 15 * bytes + 7, "{name}");
        assert_eq!(layout.gpu_resident_bytes, layout.tensor_bytes);
        assert_eq!(layout.type_bytes[&ggml_type], 15 * bytes);
        assert_eq!(layout.data_offset % 32, 0);
    }
}

#[test]
fn retired_unknown_and_partial_block_types_are_rejected() {
    for id in [4, 5, 31, 32, 33, 36, 37, 38, 44, 1_000, u32::MAX] {
        let mut file = single(GgmlType::Q8_0);
        file.tensors[0].type_id = id;
        assert!(
            invalid_message(read(&file)).contains("unknown or retired type"),
            "type {id}"
        );
    }
    // Rows must be whole blocks: 48 elements of Q4_K, whose blocks hold 256.
    let file = GgufFile::new().tensor("t", GgmlType::Q4K, &[48, 2]);
    assert!(invalid_message(read(&file)).contains("not whole q4_K blocks"));
}

#[test]
fn tensors_are_placed_by_the_pinned_rules_and_the_last_blocks_are_mtp() {
    let file = GgufFile::new()
        .with("general.architecture", Value::Str("qwen4exp".into()))
        .with("qwen4exp.block_count", Value::U32(3))
        .with("qwen4exp.nextn_predict_layers", Value::U32(1))
        .tensor("token_embd.weight", GgmlType::Q8_0, &[64, 10])
        .tensor("per_layer_token_embd.weight", GgmlType::Q4_0, &[64, 20])
        .tensor("output.weight", GgmlType::Q8_0, &[64, 10])
        .tensor("blk.0.attn_q.weight", GgmlType::F16, &[8, 8])
        .tensor("blk.2.attn_q.weight", GgmlType::F16, &[8, 4])
        .tensor("blk.2.nextn.enorm.weight", GgmlType::F32, &[8])
        .tensor("v.blk.2.ln1.weight", GgmlType::F32, &[16]);
    let layout = read(&file).unwrap();
    let host = 2 * 34 * 10 + 2 * 18 * 20;
    let gpu = 2 * 34 * 10 + 128 + 64 + 32 + 64;
    assert_eq!(layout.host_resident_bytes(), host);
    assert_eq!(layout.gpu_resident_bytes, gpu);
    assert_eq!(layout.mtp_bytes, 64 + 32, "blk.2 only, not v.blk.2");
    assert_eq!(layout.gpu_resident_without_mtp(), gpu - 96);
    assert_eq!(layout.block_bytes, [128, 0, 96]);
    assert_eq!(layout.output_bytes, 2 * 34 * 10 + 64, "output and v.blk.2");

    // Without nextn_predict_layers, or for another architecture's key, no
    // block is a prediction block.
    let mut other = file.clone();
    other.metadata[2].0 = "llama.nextn_predict_layers".into();
    let layout = read(&other).unwrap();
    assert_eq!(layout.nextn_predict_layers, 0);
    assert_eq!(layout.mtp_bytes, 0);
}

#[test]
fn an_alignment_key_pads_offsets_and_the_data_section() {
    let file = GgufFile::new()
        .with("general.alignment", Value::U32(64))
        .tensor("a", GgmlType::Mxfp4, &[32, 3])
        .tensor("b", GgmlType::F32, &[3]);
    let header = file.header();
    assert_eq!(header.len() % 64, 0);
    let layout = read(&file).unwrap();
    assert_eq!(layout.alignment, 64);
    assert_eq!(layout.data_offset, header.len() as u64);
    assert_eq!(layout.tensor_bytes, 51 + 12);

    // At an alignment of 128, `b` starts at 128 and offset 64 is refused.
    let mut wider = file.clone();
    wider.metadata[0].1 = Value::U32(128);
    assert!(read(&wider).is_ok());
    wider.tensors[1].offset = Some(64);
    assert!(invalid_message(read(&wider)).contains("tensor b has offset 64, expected 128"));

    for (value, message) in [
        (Value::U32(0), "alignment 0 is not a power of two"),
        (Value::U32(48), "alignment 48 is not a power of two"),
        (Value::U64(64), "general.alignment is not a UINT32"),
    ] {
        let mut file = file.clone();
        file.metadata[0].1 = value;
        assert!(invalid_message(read(&file)).contains(message));
    }
}

#[test]
fn structural_errors_of_gguf_cpp_are_rejected() {
    let base = || {
        GgufFile::new()
            .with("general.architecture", Value::Str("test".into()))
            .tensor("a", GgmlType::F32, &[4, 4])
            .tensor("b", GgmlType::F32, &[4])
    };
    assert!(read(&base()).is_ok());

    let mut bytes = base().header();
    bytes[0] = b'X';
    assert!(matches!(
        read_bytes(&bytes, base().file_len()),
        Err(GgufError::NotGguf)
    ));
    for version in [0, 1, 4, 0x0300_0000] {
        let mut file = base();
        file.version = version;
        assert!(matches!(
            read(&file),
            Err(GgufError::UnsupportedVersion(found)) if found == version
        ));
    }
    let mut v2 = base();
    v2.version = 2;
    assert_eq!(read(&v2).unwrap().version, 2);

    type Change = fn(&mut GgufFile);
    let cases: [(&str, Change); 9] = [
        ("duplicate metadata key general.architecture", |file| {
            file.metadata
                .push(("general.architecture".into(), Value::Str("x".into())))
        }),
        ("metadata key 1 is empty", |file| {
            file.metadata.push((String::new(), Value::U8(1)))
        }),
        ("holds nested arrays", |file| {
            file.metadata
                .push(("x".into(), Value::Array(9, Vec::new())))
        }),
        ("duplicate tensor name a", |file| {
            file.tensors[1].name = "a".into()
        }),
        ("tensor 1's name is too long", |file| {
            file.tensors[1].name = "n".repeat(64)
        }),
        ("tensor b has 5 dimensions", |file| {
            file.tensors[1].shape = vec![1; 5]
        }),
        ("tensor b has a negative dimension", |file| {
            file.tensors[1].shape = vec![4, -1]
        }),
        ("tensor b's element count overflows", |file| {
            file.tensors[1].shape = vec![1 << 32, 1 << 32]
        }),
        ("tensor b has offset 0, expected 64", |file| {
            file.tensors[1].offset = Some(0)
        }),
    ];
    for (message, change) in cases {
        let mut file = base();
        change(&mut file);
        let found = invalid_message(read(&file));
        assert!(found.contains(message), "{found:?} lacks {message:?}");
    }
    let header = unknown_scalar_type();
    let found = invalid_message(read_bytes(&header, header.len() as u64));
    assert!(found.contains("key x has unknown value type 13"), "{found}");

    // A 63-byte name is the longest llama.cpp accepts.
    let mut file = base();
    file.tensors[1].name = "n".repeat(63);
    assert!(read(&file).is_ok());

    // Tensor data must lie inside the file.
    let file = base();
    let found = invalid_message(read_bytes(&file.header(), file.file_len() - 1));
    assert!(found.contains("tensor b ends at byte"), "{found}");
}

/// A header whose one metadata entry has value type 13.
fn unknown_scalar_type() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend(MAGIC);
    out.extend(3_u32.to_le_bytes());
    out.extend(0_u64.to_le_bytes());
    out.extend(1_u64.to_le_bytes());
    write_string(&mut out, "x");
    out.extend(13_u32.to_le_bytes());
    out.extend([0; 8]);
    out
}

/// A reader that counts the bytes it hands out.
struct Counting<'a> {
    inner: Cursor<&'a [u8]>,
    read: u64,
}

impl Read for Counting<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.read += count as u64;
        Ok(count)
    }
}

#[test]
fn truncated_headers_fail_at_every_cut_without_reading_past_it() {
    let (file, facts) = from_summary(Q3_K_M);
    let header = file.header();
    // Every cut inside the counts and first entries, then every 97th byte
    // to the end of the tensor table.
    let table_end = file.header_unpadded().len();
    let cuts = (0..256)
        .chain((256..table_end).step_by(97))
        .chain([table_end - 1]);
    for cut in cuts {
        let bytes = &header[..cut];
        // The file is as long as the cut: lengths are checked against it.
        assert!(
            matches!(
                read_bytes(bytes, cut as u64),
                Err(GgufError::Truncated { .. })
            ),
            "cut at {cut}"
        );
        // The file claims its full length but the reader ends early.
        let mut counting = Counting {
            inner: Cursor::new(bytes),
            read: 0,
        };
        let result = GgufLayout::read(
            &mut counting,
            facts.file_bytes,
            &LLAMA_CPP_PLACEMENT,
            &HeaderLimits::DEFAULT,
        );
        assert!(
            matches!(result, Err(GgufError::Truncated { .. })),
            "cut at {cut}: {result:?}"
        );
        assert!(counting.read <= cut as u64);
    }
}

#[test]
fn oversized_declarations_fail_before_reading_or_allocating_them() {
    let limits = HeaderLimits::DEFAULT;
    let prefix = |tensors: u64, entries: u64| {
        let mut out = Vec::new();
        out.extend(MAGIC);
        out.extend(3_u32.to_le_bytes());
        out.extend(tensors.to_le_bytes());
        out.extend(entries.to_le_bytes());
        out
    };
    let huge = 1_u64 << 40;
    let file_len = 1_u64 << 50;
    let run = |bytes: Vec<u8>, file_len: u64, limits: &HeaderLimits| {
        let mut counting = Counting {
            inner: Cursor::new(&bytes),
            read: 0,
        };
        let result = GgufLayout::read(&mut counting, file_len, &LLAMA_CPP_PLACEMENT, limits);
        (result, counting.read, bytes.len() as u64)
    };

    // Counts beyond the limits, and negative counts.
    let (result, _, _) = run(prefix(limits.max_tensors + 1, 0), file_len, &limits);
    assert!(matches!(
        result,
        Err(GgufError::TooMany { what: "tensors", count, .. }) if count == limits.max_tensors + 1
    ));
    let (result, _, _) = run(
        prefix(0, limits.max_metadata_entries + 1),
        file_len,
        &limits,
    );
    assert!(matches!(
        result,
        Err(GgufError::TooMany {
            what: "metadata entries",
            ..
        })
    ));
    let (result, _, _) = run(prefix(u64::MAX, 0), file_len, &limits);
    assert!(invalid_message(result).contains("number of tensors is negative"));

    // Strings and arrays that claim more than the file or the limit holds.
    let mut string = prefix(0, 1);
    write_string(&mut string, "general.name");
    string.extend(8_u32.to_le_bytes());
    string.extend(u64::MAX.to_le_bytes());
    let (result, read, len) = run(string.clone(), file_len, &limits);
    assert!(matches!(result, Err(GgufError::Invalid(_))), "{result:?}");
    assert!(read <= len);
    let mut string = prefix(0, 1);
    write_string(&mut string, "general.name");
    string.extend(8_u32.to_le_bytes());
    string.extend(huge.to_le_bytes());
    let (result, read, len) = run(string.clone(), file_len, &limits);
    assert!(matches!(result, Err(GgufError::HeaderTooLarge { .. })));
    assert!(read <= len);
    let (result, _, _) = run(string, 1 << 20, &limits);
    assert!(matches!(result, Err(GgufError::Truncated { .. })));

    for element_type in [8_u32, 4, 12] {
        let mut array = prefix(0, 1);
        write_string(&mut array, "tokenizer.ggml.tokens");
        array.extend(9_u32.to_le_bytes());
        array.extend(element_type.to_le_bytes());
        array.extend(huge.to_le_bytes());
        let (result, read, len) = run(array, file_len, &limits);
        assert!(
            matches!(result, Err(GgufError::HeaderTooLarge { .. })),
            "{element_type}: {result:?}"
        );
        assert!(read <= len);
    }

    // A tensor table longer than the file.
    let (result, _, _) = run(prefix(1_000, 0), 4_096, &limits);
    assert!(matches!(result, Err(GgufError::Truncated { .. })));

    // The catalog's real header, about 10.5 MiB with its tokenizer, is
    // modelled by a 10 MiB string; a lower limit refuses it after reading
    // at most the limit.
    let (file, facts) = from_summary(Q3_K_M);
    let tokenizer = file
        .with("tokenizer.chat_template", Value::Str("x".repeat(10 << 20)))
        .header();
    assert!(
        GgufLayout::read(
            Cursor::new(&tokenizer),
            facts.file_bytes,
            &LLAMA_CPP_PLACEMENT,
            &limits,
        )
        .is_ok()
    );
    let small = HeaderLimits {
        max_header_bytes: 4 << 20,
        ..limits
    };
    let mut counting = Counting {
        inner: Cursor::new(&tokenizer),
        read: 0,
    };
    let result = GgufLayout::read(
        &mut counting,
        facts.file_bytes,
        &LLAMA_CPP_PLACEMENT,
        &small,
    );
    assert!(matches!(
        result,
        Err(GgufError::HeaderTooLarge { limit }) if limit == 4 << 20
    ));
    assert!(counting.read <= 4 << 20);
}

#[test]
fn metadata_of_every_type_is_skipped_and_integers_of_any_width_read() {
    let file = GgufFile::new()
        .with("general.architecture", Value::Str("arch".into()))
        .with("a.u8", Value::U8(1))
        .with("a.i8", Value::I8(-1))
        .with("a.u16", Value::U16(2))
        .with("a.i16", Value::I16(-2))
        .with("a.i32", Value::I32(-3))
        .with("a.f32", Value::F32(1.5))
        .with("a.bool", Value::Bool(true))
        .with("a.u64", Value::U64(4))
        .with("a.i64", Value::I64(-4))
        .with("a.f64", Value::F64(2.5))
        .with("a.tokens", Value::Array(8, vec![Value::Str("x".into()); 3]))
        .with("a.scores", Value::Array(6, vec![Value::F32(0.5); 3]))
        .with("arch.block_count", Value::I16(12))
        .with("arch.nextn_predict_layers", Value::U64(2))
        .tensor("blk.10.w", GgmlType::F32, &[4])
        .tensor("blk.11.w", GgmlType::F32, &[4])
        .tensor("blk.9.w", GgmlType::F32, &[4]);
    let layout = read(&file).unwrap();
    assert_eq!(layout.block_count, Some(12));
    assert_eq!(layout.nextn_predict_layers, 2);
    assert_eq!(layout.mtp_bytes, 32);

    // A negative block count is not a count.
    let mut negative = file.clone();
    negative.metadata[13].1 = Value::I32(-12);
    let layout = read(&negative).unwrap();
    assert_eq!(layout.block_count, None);
    assert_eq!(layout.mtp_bytes, 0);
}

#[test]
fn a_sparse_file_reads_from_disk_without_its_data() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("model.gguf");
    let (file, _) = from_summary(PROJECTOR);
    file.write_sparse(&path).unwrap();
    let layout =
        GgufLayout::read_file(&path, &LLAMA_CPP_PLACEMENT, &HeaderLimits::DEFAULT).unwrap();
    assert_eq!(layout.gpu_resident_bytes, 899_263_424);
    assert!(matches!(
        GgufLayout::read_file(
            &directory.path().join("missing.gguf"),
            &LLAMA_CPP_PLACEMENT,
            &HeaderLimits::DEFAULT
        ),
        Err(GgufError::Io(_))
    ));
}

#[test]
fn only_growing_kv_blocks_are_charged_per_token_for_muse_and_nano() {
    let muse = GgufFile::new()
        .with("general.architecture", Value::Str("muse-glimmer".into()))
        .with("muse-glimmer.block_count", Value::U32(2))
        .with(
            "muse-glimmer.attention.sliding_window_pattern",
            Value::Array(7, vec![Value::Bool(true), Value::Bool(false)]),
        )
        .tensor("blk.0.attn_k.weight", GgmlType::F16, &[8])
        .tensor("blk.1.attn_k.weight", GgmlType::F16, &[8]);
    let nano = GgufFile::new()
        .with("general.architecture", Value::Str("nemochonk".into()))
        .with("nemochonk.block_count", Value::U32(3))
        .with("nemochonk.nextn_predict_layers", Value::U32(1))
        .tensor("blk.0.attn_k.weight", GgmlType::F16, &[8])
        .tensor("blk.1.attn_k.weight", GgmlType::F16, &[8])
        .tensor("blk.1.indexer.attn_k.weight", GgmlType::F16, &[8])
        .tensor("blk.2.indexer.attn_k.weight", GgmlType::F16, &[8]);
    for file in [muse, nano] {
        assert_eq!(read(&file).unwrap().attention_blocks, [1]);
    }
}

#[test]
fn blocks_sum_their_tensors_and_attention_blocks_hold_kv() {
    let file = GgufFile::new()
        .with("general.architecture", Value::Str("qwen4exp".into()))
        .with("qwen4exp.block_count", Value::U32(4))
        .with("qwen4exp.nextn_predict_layers", Value::U32(1))
        .tensor("output_norm.weight", GgmlType::F32, &[8])
        .tensor("blk.0.attn_k.weight", GgmlType::F16, &[8, 4])
        .tensor("blk.0.attn_k_norm.weight", GgmlType::F32, &[8])
        .tensor("blk.1.attn_k_norm.weight", GgmlType::F32, &[8])
        .tensor("blk.1.ssm_a", GgmlType::F32, &[4])
        .tensor("blk.2.attn_k.bias", GgmlType::F32, &[4])
        .tensor("blk.3.attn_k.weight", GgmlType::F16, &[8, 2])
        .tensor("blk.x.attn_k.weight", GgmlType::F16, &[8]);
    let layout = read(&file).unwrap();
    assert_eq!(layout.block_bytes, [64 + 32, 32 + 16, 16, 32]);
    // An `attn_k` tensor marks a block that holds KV cache; `attn_k_norm`
    // alone does not, and the prediction block blk.3 holds none.
    assert_eq!(layout.attention_blocks, [0, 2]);
    assert_eq!(layout.mtp_bytes, 32);
    // A tensor whose name has no block number belongs to no block.
    assert_eq!(layout.output_bytes, 32 + 16);
    assert_eq!(
        layout.block_bytes.iter().sum::<u64>() + layout.output_bytes,
        layout.gpu_resident_bytes
    );

    // A block past the declared count is one llama.cpp's loader refuses,
    // so the header is refused too, wherever its tensor is placed.
    for name in ["blk.4.attn_k.weight", "blk.17.ffn_up.weight"] {
        let past = file.clone().tensor(name, GgmlType::F16, &[8]);
        let block = name.split('.').nth(1).unwrap();
        assert_eq!(
            invalid_message(read(&past)),
            format!("tensor {name} is in block {block}, but the header declares 4 blocks")
        );
    }
    let last = file
        .clone()
        .tensor("blk.3.ffn_up.weight", GgmlType::F16, &[8]);
    assert_eq!(
        read(&last).unwrap().block_bytes,
        [64 + 32, 32 + 16, 16, 32 + 16]
    );

    // Without a block count no tensor belongs to a block.
    let mut unnamed = file.clone();
    unnamed.metadata[1].0 = "llama.block_count".into();
    let layout = read(&unnamed).unwrap();
    assert!(layout.block_bytes.is_empty() && layout.attention_blocks.is_empty());
    assert_eq!(layout.output_bytes, layout.gpu_resident_bytes);

    // A block count above the tensor limit cannot describe a loadable file.
    let limits = HeaderLimits {
        max_tensors: 3,
        ..HeaderLimits::DEFAULT
    };
    let mut few = GgufFile::new()
        .with("general.architecture", Value::Str("qwen4exp".into()))
        .with("qwen4exp.block_count", Value::U32(4))
        .tensor("blk.0.attn_k.weight", GgmlType::F16, &[8, 4]);
    assert!(matches!(
        read_with(&few, &limits),
        Err(GgufError::TooMany {
            what: "blocks",
            count: 4,
            limit: 3
        })
    ));
    few.metadata[1].1 = Value::U32(3);
    assert_eq!(read_with(&few, &limits).unwrap().block_bytes, [64, 0, 0]);
}
