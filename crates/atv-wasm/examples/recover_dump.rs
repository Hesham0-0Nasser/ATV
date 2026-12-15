//! Native half of the step 2 check: repair every group of a soft dump (the
//! cell values the browser's GPU reader saw, saved by the spike's test page)
//! with the same code the WebAssembly build runs, and compare with the
//! groups as they were drawn (from the spike's reference file).
//!
//!   cargo run --release -p atv-wasm --example recover_dump -- <dump> [<reference>]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Instant;

use atv_wasm::safe;

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dump = std::fs::read(&args[0]).expect("read the dump");
    assert_eq!(&dump[..8], b"ATVSOFT1", "not a soft dump");
    let [height, cell, parity, cells, groups, first] =
        [8, 12, 16, 20, 24, 28].map(|o| u32_at(&dump, o));
    let reader = safe::group_reader(height, cell, parity).expect("grid");
    assert_eq!(reader.cells(), cells as usize);
    let block_len = reader.block_len();
    let frame = cells as usize * 15;
    let mut all = vec![0u8; block_len * groups as usize];
    let mut repaired = Vec::new();
    let mut seconds = 0f64;
    let mut offset = 32;
    for g in 0..groups as usize {
        let mask = u32_at(&dump, offset);
        let soft = &dump[offset + 4..offset + 4 + frame];
        offset += 4 + frame;
        let start = Instant::now();
        let result = safe::recover(
            &reader,
            soft,
            mask,
            &mut all[g * block_len..(g + 1) * block_len],
        );
        seconds += start.elapsed().as_secs_f64();
        if result.is_none() {
            all[g * block_len..(g + 1) * block_len].fill(0);
        }
        repaired.push(result.map_or(-1, |r| r as i64));
    }
    let hash: String = safe::sha256(&all)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    println!("groups {groups} (from {first}), block {block_len} bytes");
    println!("failed {}", repaired.iter().filter(|&&r| r < 0).count());
    println!("repaired bytes {:?}", repaired);
    println!("sha256 {hash}");
    println!(
        "native {:.2} ms per group",
        seconds * 1000.0 / f64::from(groups)
    );

    // Ground truth: the same groups from the reference (the original video's
    // cells read natively), drawn as sure +-127 values.
    if let Some(path) = args.get(1) {
        let reference = std::fs::read(path).expect("read the reference");
        assert_eq!(&reference[..8], b"ATVREF01");
        let capacity = cells as usize / 8;
        let mut matching = 0;
        let mut clean_seconds = 0f64;
        for g in 0..groups as usize {
            let mut soft = vec![0u8; frame];
            for f in 0..15 {
                let video_frame = 2 + (first as usize + g) * 15 + f;
                let bits =
                    &reference[32 + video_frame * capacity..32 + (video_frame + 1) * capacity];
                for c in 0..cells as usize {
                    let one = bits[c / 8] & (0x80 >> (c % 8)) != 0;
                    soft[f * cells as usize + c] = if one { 127 } else { 129 }; // 129 = -127
                }
            }
            let mut truth = vec![0u8; block_len];
            let start = Instant::now();
            safe::recover(&reader, &soft, 0x7fff, &mut truth).expect("the original repairs");
            clean_seconds += start.elapsed().as_secs_f64();
            if truth == all[g * block_len..(g + 1) * block_len] {
                matching += 1;
            }
        }
        println!("groups equal to the original: {matching} of {groups}");
        println!(
            "native {:.2} ms per clean group",
            clean_seconds * 1000.0 / f64::from(groups)
        );
    }
}
