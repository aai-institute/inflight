//! Times `by_packs` on 16 columns in the layouts a caller holds them: rows of `[f64; 16]`, wider
//! than a pack and copied in row chunks, and column-major data, copied from its slices. No
//! dependency: the fastest of many runs, per call, in nanoseconds per row.
//!
//! `cargo bench --features pack --bench pack`; to judge a change, run it at the base commit and
//! on the working tree, one after the other, a few times.

use dyn_stack::{MemBuffer, MemStack, StackReq};
use inflight::pack::{by_packs, scratch_for, ColumnMajor, PackMut, Packing};
use std::hint::black_box;
use std::time::Instant;

const ROWS: usize = 4096;
const RUNS: usize = 400;

fn kernel(pack: PackMut<'_, f64>, _: &mut MemStack) -> Result<(), ()> {
    let width = pack.width();
    for row in pack.into_flat().chunks_exact_mut(width) {
        row.iter_mut().for_each(|v| *v = 2.0 * *v + 1.0);
    }
    Ok(())
}

/// The fastest of `RUNS` calls of `call`, in ns per row.
fn fastest(mut call: impl FnMut()) -> f64 {
    let best = (0..RUNS).map(|_| {
        let start = Instant::now();
        call();
        start.elapsed()
    });
    best.min().unwrap().as_nanos() as f64 / ROWS as f64
}

fn main() {
    let packing = Packing::exact();
    let mut rows: Vec<[f64; 16]> = vec![[1.0; 16]; ROWS];
    let need = scratch_for::<f64, _>(&mut rows[..], packing, |_| StackReq::EMPTY);
    let mut buffer = MemBuffer::new(need);
    let time = fastest(|| {
        by_packs(&mut rows[..], packing, MemStack::new(&mut buffer), kernel).unwrap();
        black_box(&rows);
    });
    println!("Vec<[f64; 16]>  {time:7.2} ns/row");

    let mut data = vec![1.0; ROWS * 16];
    let mut block = ColumnMajor::new(&mut data, ROWS).unwrap();
    let need = scratch_for::<f64, _>(&mut block, packing, |_| StackReq::EMPTY);
    let mut buffer = MemBuffer::new(need);
    let time = fastest(|| {
        by_packs(&mut block, packing, MemStack::new(&mut buffer), kernel).unwrap();
        black_box(&block);
    });
    println!("ColumnMajor     {time:7.2} ns/row");
}
