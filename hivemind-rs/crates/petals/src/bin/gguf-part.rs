//! `gguf-part <model.gguf> <out.gguf> head|<start>..<end>`: writes one part of a model, for checks by hand.

use hivemind_petals::shard::{GgufIndex, Part};
use std::fs::File;
use std::io::{BufWriter, Write};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [model, out, part] = arguments.as_slice() else {
        return Err("usage: gguf-part <model.gguf> <out.gguf> head|<start>..<end>".into());
    };
    let part = if part == "head" {
        Part::Head
    } else {
        let (start, end) = part.split_once("..").ok_or("expected <start>..<end>")?;
        Part::Layers {
            start: start.parse()?,
            end: end.parse()?,
        }
    };
    let mut source = File::open(model)?;
    let index = GgufIndex::read(&mut source)?;
    let mut writer = BufWriter::new(File::create(out)?);
    index.write_part(part, &mut source, &mut writer)?;
    writer.flush()?;
    println!(
        "{} layers={} hidden={}",
        index.architecture(),
        index.layers(),
        index.hidden()
    );
    Ok(())
}
