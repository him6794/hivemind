use super::*;
use std::io::Cursor as IoCursor;

const HIDDEN: u64 = 4;

fn entry(out: &mut Vec<u8>, key: &str, value_type: u32, value: &[u8]) {
    put_string(out, key);
    out.extend_from_slice(&value_type.to_le_bytes());
    out.extend_from_slice(value);
}

fn text(value: &str) -> Vec<u8> {
    let mut out = Vec::new();
    put_string(&mut out, value);
    out
}

/// A model of `layers` layers. Every tensor is filled with its own byte.
fn model(architecture: &str, layers: u32, tied: bool) -> Vec<u8> {
    let mut names = vec![("token_embd.weight".to_string(), vec![HIDDEN, 3])];
    for layer in 0..layers {
        names.push((format!("blk.{layer}.attn_q.weight"), vec![HIDDEN, HIDDEN]));
    }
    names.push(("rope_freqs.weight".into(), vec![HIDDEN]));
    names.push(("output_norm.weight".into(), vec![HIDDEN]));
    if !tied {
        names.push(("output.weight".into(), vec![HIDDEN, 3]));
    }
    let mut out = b"GGUF".to_vec();
    out.extend_from_slice(&3u32.to_le_bytes());
    out.extend_from_slice(&(names.len() as u64).to_le_bytes());
    out.extend_from_slice(&5u64.to_le_bytes());
    entry(
        &mut out,
        "general.architecture",
        STRING,
        &text(architecture),
    );
    let key = |suffix: &str| format!("{architecture}.{suffix}");
    entry(&mut out, &key("block_count"), UINT32, &layers.to_le_bytes());
    entry(
        &mut out,
        &key("embedding_length"),
        UINT32,
        &(HIDDEN as u32).to_le_bytes(),
    );
    let mut heads = UINT32.to_le_bytes().to_vec();
    heads.extend_from_slice(&u64::from(layers).to_le_bytes());
    for layer in 0..layers {
        heads.extend_from_slice(&(10 + layer).to_le_bytes());
    }
    entry(&mut out, &key("attention.head_count_kv"), ARRAY, &heads);
    entry(&mut out, "tokenizer.ggml.model", STRING, &text("gpt2"));
    let mut data = Vec::new();
    for (index, (name, dims)) in names.iter().enumerate() {
        put_string(&mut out, name);
        out.extend_from_slice(&(dims.len() as u32).to_le_bytes());
        for dim in dims {
            out.extend_from_slice(&dim.to_le_bytes());
        }
        out.extend_from_slice(&F32.to_le_bytes());
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        let size = dims.iter().product::<u64>() as usize * 4;
        data.extend(std::iter::repeat_n(index as u8 + 1, size));
        data.resize(data.len().next_multiple_of(32), 0);
    }
    out.resize(out.len().next_multiple_of(32), 0);
    out.extend_from_slice(&data);
    out
}

fn cut(model: &[u8], part: Part) -> (GgufIndex, Vec<u8>) {
    let index = GgufIndex::read(&mut IoCursor::new(model)).unwrap();
    // Everything outside the ranges the part asked for is wiped first.
    let mut sparse = vec![0xEE; model.len()];
    for range in index.byte_ranges(part).unwrap() {
        let range = range.start as usize..range.end as usize;
        sparse[range.clone()].copy_from_slice(&model[range]);
    }
    let mut out = Vec::new();
    index
        .write_part(part, &mut IoCursor::new(sparse), &mut out)
        .unwrap();
    let cut = GgufIndex::read(&mut IoCursor::new(&out)).unwrap();
    (cut, out)
}

fn first_byte(index: &GgufIndex, file: &[u8], name: &str) -> Option<u8> {
    index
        .tensor(name)
        .map(|tensor| file[tensor.offset as usize])
}

#[test]
fn a_middle_part_holds_only_its_layers_and_a_one_word_vocabulary() {
    let (part, file) = cut(&model("llama", 5, false), Part::Layers { start: 1, end: 3 });
    assert_eq!(part.layers(), 2);
    // Tensor 0 is the embedding, so layer 1 is filled with 3.
    assert_eq!(first_byte(&part, &file, "blk.0.attn_q.weight"), Some(3));
    assert_eq!(first_byte(&part, &file, "blk.1.attn_q.weight"), Some(4));
    assert_eq!(part.tensor("token_embd.weight").unwrap().dims, [HIDDEN, 1]);
    assert!(part.tensor("output.weight").is_none());
    assert!(part.tensor("rope_freqs.weight").is_some());
    assert_eq!(part.number("llama.vocab_size"), Some(1));
    let heads = part
        .key_values
        .iter()
        .find(|entry| entry.key == "llama.attention.head_count_kv")
        .unwrap();
    assert_eq!(heads.value[4..12], 2u64.to_le_bytes());
    assert_eq!(heads.value[12..16], 11u32.to_le_bytes());
    let tokenizers = part
        .key_values
        .iter()
        .filter(|entry| entry.key == "tokenizer.ggml.model")
        .count();
    assert_eq!(tokenizers, 1);
}

#[test]
fn the_last_part_produces_logits_with_the_models_own_output_matrix() {
    let (part, file) = cut(&model("qwen2", 4, false), Part::Layers { start: 3, end: 4 });
    // Order: embedding 1, layers 2..=5, rope 6, norm 7, output 8.
    assert_eq!(first_byte(&part, &file, "token_embd.weight"), Some(8));
    assert_eq!(first_byte(&part, &file, "output_norm.weight"), Some(7));
    let (tied, file) = cut(&model("qwen2", 4, true), Part::Layers { start: 3, end: 4 });
    assert_eq!(first_byte(&tied, &file, "token_embd.weight"), Some(1));
}

#[test]
fn ranges_leave_out_the_layers_of_others() {
    let bytes = model("qwen3", 6, true);
    let index = GgufIndex::read(&mut IoCursor::new(&bytes)).unwrap();
    let part = Part::Layers { start: 0, end: 1 };
    let read: u64 = index
        .byte_ranges(part)
        .unwrap()
        .iter()
        .map(|range| range.end - range.start)
        .sum();
    assert_eq!(read, index.header_len() + index.part_bytes(part).unwrap());
    let others = index.tensor("blk.3.attn_q.weight").unwrap().offset;
    let ranges = index.byte_ranges(part).unwrap();
    assert!(!ranges.iter().any(|range| range.contains(&others)));
}

#[test]
fn unknown_architectures_bad_ranges_and_broken_headers_are_refused() {
    let read = |bytes: &[u8]| GgufIndex::read(&mut IoCursor::new(bytes));
    assert!(matches!(
        read(&model("gemma3", 2, true)),
        Err(ShardError::Unsupported(_))
    ));
    let bytes = model("llama", 2, true);
    let index = read(&bytes).unwrap();
    for (start, end) in [(0, 3), (1, 1), (2, 1)] {
        assert!(index.byte_ranges(Part::Layers { start, end }).is_err());
    }
    assert!(matches!(
        GgufIndex::parse(&bytes[..100], bytes.len() as u64),
        Err(ShardError::Incomplete)
    ));
    // Every truncation is an error, never a panic.
    for length in 0..index.header_len() as usize {
        assert!(read(&bytes[..length]).is_err());
    }
    let mut huge = bytes.clone();
    huge[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(read(&huge).is_err());
}
