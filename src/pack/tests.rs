use super::*;
use dyn_stack::MemBuffer;

/// Doubles each entry and adds its row: the same for a column whatever pack it rides in.
fn kernel(pack: PackMut<'_, f64>, _: &mut MemStack) -> Result<(), ()> {
    let width = pack.width();
    for (i, row) in pack.into_flat().chunks_exact_mut(width).enumerate() {
        row.iter_mut().for_each(|v| *v = 2.0 * *v + i as f64);
    }
    Ok(())
}

fn expected(columns: &[Vec<f64>]) -> Vec<Vec<f64>> {
    let each = |c: &Vec<f64>| {
        c.iter()
            .enumerate()
            .map(|(i, v)| 2.0 * v + i as f64)
            .collect()
    };
    columns.iter().map(each).collect()
}

fn columns(rows: usize, count: usize) -> Vec<Vec<f64>> {
    (0..count)
        .map(|c| (0..rows).map(|i| (c * 100 + i) as f64).collect())
        .collect()
}

fn run<M: MatrixMut<f64> + ?Sized>(block: &mut M, packing: Packing) {
    let need = scratch_for::<f64, _>(block, packing, |_| StackReq::EMPTY);
    let mut buffer = MemBuffer::new(need);
    by_packs(block, packing, MemStack::new(&mut buffer), kernel).unwrap();
}

const PACKINGS: [Packing; 3] = [Packing::exact(), Packing::padded(), Packing::even()];

#[test]
fn packings_split_columns_as_they_say() {
    let plan = |packing: Packing, n| packing.packs(n).collect::<Vec<_>>();
    assert!(PACKINGS.iter().all(|&p| plan(p, 0).is_empty()));
    assert_eq!(plan(Packing::exact(), 7), [(7, 7)]);
    assert_eq!(plan(Packing::exact(), 9), [(8, 8), (1, 1)]);
    assert_eq!(plan(Packing::exact(), 15), [(8, 8), (7, 7)]);
    assert_eq!(plan(Packing::padded(), 6), [(6, 6)]);
    assert_eq!(plan(Packing::padded(), 15), [(8, 8), (8, 7)]);
    assert_eq!(plan(Packing::even(), 8), [(8, 8)]);
    assert_eq!(plan(Packing::even(), 9), [(5, 5), (4, 4)]);
    assert_eq!(plan(Packing::even(), 13), [(7, 7), (6, 6)]);
    assert_eq!(plan(Packing::even(), 17), [(6, 6), (6, 6), (5, 5)]);
    assert_eq!(plan(Packing::exact().up_to(4), 9), [(4, 4), (4, 4), (1, 1)]);
    assert_eq!(plan(Packing::padded().up_to(4), 7), [(4, 4), (4, 3)]);
    assert_eq!(plan(Packing::even().up_to(4), 9), [(3, 3), (3, 3), (3, 3)]);
    assert_eq!(plan(Packing::even().up_to(16), 17), [(9, 9), (8, 8)]);
}

#[test]
fn a_spare_column_comes_in_zero() {
    let mut slices = columns(5, 15);
    let mut spares = Vec::new();
    let mut block = Columns::new(&mut slices).unwrap();
    let need = scratch_for::<f64, _>(&mut block, Packing::padded(), |_| StackReq::EMPTY);
    let mut buffer = MemBuffer::new(need);
    let stack = MemStack::new(&mut buffer);
    let ran = by_packs(&mut block, Packing::padded(), stack, |pack, _| {
        let width = pack.width();
        let data = pack.into_flat();
        let spare = data.iter().skip(width - 1).step_by(width);
        spares.push(spare.copied().collect::<Vec<_>>());
        data.fill(9.0);
        Ok::<(), ()>(())
    });
    ran.unwrap();
    assert_eq!(spares[1], [0.0; 5]);
}

#[test]
fn scratch_covers_every_width_the_plan_runs() {
    // A kernel that needs most for one column alone: Exact's nine are eight and one.
    let floats = |width: usize| if width == 1 { 100 } else { 1 };
    let need = |width| StackReq::new::<f64>(floats(width));
    for packing in PACKINGS {
        let mut slices = columns(5, 9);
        let mut block = Columns::new(&mut slices).unwrap();
        let exact = scratch_for::<f64, _>(&mut block, packing, need);
        let bound = scratch_bound::<f64>(5, 9, packing, need);
        assert!(exact.size_bytes() <= bound.size_bytes());
        let mut buffer = MemBuffer::new(exact);
        let ran = by_packs(
            &mut block,
            packing,
            MemStack::new(&mut buffer),
            |pack, stack| {
                let _ = stack.make_with(floats(pack.width()), |_| 0.0);
                Ok::<(), ()>(())
            },
        );
        ran.unwrap();
    }
    // Three staged columns padded to four: the bound covers the spare column and its kernel.
    let padded = Packing::padded().up_to(4);
    let mut data = columns(5, 3).concat();
    let mut block = ColumnMajor::new(&mut data, 5).unwrap();
    let mut buffer = MemBuffer::new(scratch_bound::<f64>(5, 3, padded, need));
    let ran = by_packs(
        &mut block,
        padded,
        MemStack::new(&mut buffer),
        |pack, stack| {
            assert_eq!(pack.width(), 4);
            let _ = stack.make_with(floats(pack.width()), |_| 0.0);
            Ok::<(), ()>(())
        },
    );
    ran.unwrap();
}

#[test]
fn every_layout_gives_each_column_what_it_gets_alone() {
    // In one pass over the rows, and in several.
    let cases = [1, 2, 7, 9, 20]
        .map(|n| (5, n))
        .into_iter()
        .chain([(ONE_PASS + PASS + 3, 15)]);
    for ((rows, count), packing) in cases.flat_map(|n| PACKINGS.map(|p| (n, p))) {
        let mut slices = columns(rows, count);
        let want = expected(&slices);
        run(&mut Columns::new(&mut slices).unwrap(), packing);
        assert_eq!(slices, want, "Columns, {rows} by {count}, {packing:?}");

        let mut data: Vec<f64> = columns(rows, count).concat();
        run(&mut ColumnMajor::new(&mut data, rows).unwrap(), packing);
        assert_eq!(
            data,
            want.concat(),
            "ColumnMajor, {rows} by {count}, {packing:?}"
        );

        let mut data: Vec<f64> = columns(rows, count).concat();
        run(
            &mut Opaque(ColumnMajor::new(&mut data, rows).unwrap()),
            packing,
        );
        assert_eq!(
            data,
            want.concat(),
            "Opaque, {rows} by {count}, {packing:?}"
        );
    }
    let mut rows: Vec<[f64; 3]> = (0..5)
        .map(|i| [i as f64, (100 + i) as f64, (200 + i) as f64])
        .collect();
    run(&mut rows[..], Packing::exact());
    let want = expected(&columns(5, 3));
    assert!((0..3).all(|c| rows.iter().map(|r| r[c]).eq(want[c].iter().copied())));

    // Wider than a pack: copied in row chunks.
    let mut wide: Vec<[f64; 12]> = (0..5)
        .map(|i| std::array::from_fn(|c| (c * 100 + i) as f64))
        .collect();
    let mut in_place = wide.clone();
    run(&mut wide[..], Packing::padded());
    run(&mut in_place[..], Packing::exact().up_to(12));
    let want = expected(&columns(5, 12));
    assert!((0..12).all(|c| wide.iter().map(|r| r[c]).eq(want[c].iter().copied())));
    assert_eq!(in_place, wide);
}

/// An empty stack at an address no `f64` can sit at, whatever `buffer`'s own (16 bytes at least).
fn unaligned_empty(buffer: &mut [std::mem::MaybeUninit<u8>]) -> &mut MemStack {
    let at = buffer.as_ptr().align_offset(8) + 1;
    MemStack::new(&mut buffer[at..at])
}

#[test]
fn zero_cells_ask_no_alignment() {
    assert_eq!(
        copied::<f64>(0, Via::Staged, [8, 8], StackReq::EMPTY),
        StackReq::EMPTY
    );
    assert_eq!(
        copied::<f64>(5, Via::Slices, [1, 1], StackReq::EMPTY),
        StackReq::EMPTY
    );
    for packing in PACKINGS {
        let bound = scratch_bound::<f64>(0, 20, packing, |_| StackReq::EMPTY);
        assert_eq!(bound, StackReq::EMPTY, "{packing:?}");
    }
    let mut buffer = [std::mem::MaybeUninit::<u8>::uninit(); 16];
    for packing in PACKINGS {
        // A column alone needs no cell; no rows need none either.
        let mut data = columns(5, 1).concat();
        let mut one = ColumnMajor::new(&mut data, 5).unwrap();
        by_packs(&mut one, packing, unaligned_empty(&mut buffer), kernel).unwrap();
        assert_eq!(data, expected(&columns(5, 1)).concat());
        for count in [1, 3, 9] {
            let mut empty = vec![Vec::new(); count];
            let mut block = Columns::new(&mut empty).unwrap();
            let stack = unaligned_empty(&mut buffer);
            by_packs(&mut block, packing, stack, kernel).unwrap();
        }
    }
}

#[test]
fn one_pack_is_sized_without_its_block() {
    let need = |width: usize| StackReq::new::<f64>(3 * width + 1);
    for packing in PACKINGS
        .into_iter()
        .flat_map(|p| [p, p.up_to(4), p.up_to(12)])
    {
        for width in 1..=40 {
            let mut rows = vec![0.0; 5 * width];
            let mut block = PackMut::new(&mut rows, width);
            let with = scratch_for::<f64, _>(&mut block, packing, need);
            let without = pack_scratch::<f64>(5, width, packing, need);
            assert_eq!(without, with, "{width} columns, {packing:?}");
        }
    }
    // No columns: `[[T; 0]]` is the one block of none.
    let mut none = [[0.0; 0]; 5];
    let with = scratch_for::<f64, _>(&mut none[..], Packing::exact(), need);
    assert_eq!(pack_scratch::<f64>(5, 0, Packing::exact(), need), with);
    // A pack wider than `max_width` copies in row chunks: no staging column.
    let wide = pack_scratch::<f64>(5, 12, Packing::exact(), |_| StackReq::EMPTY);
    assert_eq!(wide, StackReq::new::<f64>(5 * 8));
    assert_eq!(
        pack_scratch::<f64>(0, 12, Packing::exact(), need),
        StackReq::EMPTY
    );
}

#[test]
fn wide_rows_are_copied_in_chunks_whatever_the_split() {
    for width in [2, 5, 8, 9, 12, 16, 17, 23] {
        for packing in PACKINGS
            .into_iter()
            .flat_map(|p| [p, p.up_to(1), p.up_to(3), p.up_to(8)])
        {
            let rows = 5;
            let mut wide: Vec<f64> = (0..rows * width)
                .map(|at| ((at % width) * 100 + at / width) as f64)
                .collect();
            let want = expected(&columns(rows, width));
            run(&mut PackMut::new(&mut wide, width), packing);
            for (c, want) in want.iter().enumerate() {
                let mut got = vec![0.0; rows];
                gather(&wide, width, c, &mut got);
                assert_eq!(&got, want, "{width} columns, column {c}, {packing:?}");
            }
        }
    }
}

#[test]
fn a_later_spare_column_is_zeroed_again() {
    // Seven columns as 4 + 3 padded to 4: the second pack holds the first's entries until reset.
    let packing = Packing::padded().up_to(4);
    let mut seen = Vec::new();
    let mut data = vec![1.0; 5 * 7];
    let mut block = PackMut::new(&mut data, 7);
    let mut buffer = MemBuffer::new(pack_scratch::<f64>(5, 7, packing, |_| StackReq::EMPTY));
    let ran = by_packs(
        &mut block,
        packing,
        MemStack::new(&mut buffer),
        |pack, _| {
            let width = pack.width();
            let flat = pack.into_flat();
            seen.push(
                flat.iter()
                    .skip(width - 1)
                    .step_by(width)
                    .copied()
                    .collect::<Vec<_>>(),
            );
            flat.fill(9.0);
            Ok::<(), ()>(())
        },
    );
    ran.unwrap();
    assert_eq!(seen, [vec![1.0; 5], vec![0.0; 5]]);
}

#[test]
fn no_rows_run_no_kernel_in_any_layout() {
    let need = |width: usize| StackReq::new::<f64>(width + 4);
    let fails = |_: PackMut<'_, f64>, _: &mut MemStack| Err::<(), _>("ran on no rows");
    let mut buffer = [std::mem::MaybeUninit::<u8>::uninit(); 16];
    for packing in PACKINGS {
        let mut flat: [f64; 0] = [];
        let mut rows: [[f64; 9]; 0] = [];
        let mut pack = [0.0; 0];
        let mut slices = vec![Vec::new(); 3];
        let mut columns = Columns::new(&mut slices).unwrap();
        let mut empty = PackMut::new(&mut pack, 12);
        assert_eq!(
            scratch_for::<f64, _>(&mut flat[..], packing, need),
            StackReq::EMPTY
        );
        assert_eq!(
            scratch_for::<f64, _>(&mut rows[..], packing, need),
            StackReq::EMPTY
        );
        assert_eq!(
            scratch_for::<f64, _>(&mut empty, packing, need),
            StackReq::EMPTY
        );
        assert_eq!(pack_scratch::<f64>(0, 3, packing, need), StackReq::EMPTY);
        assert_eq!(scratch_bound::<f64>(0, 20, packing, need), StackReq::EMPTY);
        by_packs(&mut flat[..], packing, unaligned_empty(&mut buffer), fails).unwrap();
        by_packs(&mut rows[..], packing, unaligned_empty(&mut buffer), fails).unwrap();
        by_packs(&mut empty, packing, unaligned_empty(&mut buffer), fails).unwrap();
        by_packs(&mut columns, packing, unaligned_empty(&mut buffer), fails).unwrap();
    }
}

#[test]
fn a_block_of_one_column_runs_in_place_whatever_the_packing() {
    // Padded to two, a copied column rides with a spare one; a block that is a pack does not.
    let mut buffer = [std::mem::MaybeUninit::<u8>::uninit(); 16];
    for packing in PACKINGS.into_iter().flat_map(|p| [p, p.up_to(2)]) {
        let alone = |pack: PackMut<'_, f64>, _: &mut MemStack| match pack.width() {
            1 => Ok(()),
            width => Err(width),
        };
        by_packs(
            &mut [1.0; 5][..],
            packing,
            unaligned_empty(&mut buffer),
            alone,
        )
        .unwrap();
    }
}

/// A caller's own block.
struct Opaque<'a>(ColumnMajor<'a, f64>);

impl MatrixMut<f64> for Opaque<'_> {
    fn rows(&self) -> usize {
        self.0.rows()
    }
    fn columns(&self) -> usize {
        self.0.columns()
    }
    fn read_column(&self, column: usize, into: &mut [f64]) {
        self.0.read_column(column, into);
    }
    fn write_column(&mut self, column: usize, from: &[f64]) {
        self.0.write_column(column, from);
    }
}

/// Hands `$each` the blocks of every library: rows, columns, either with gaps or backwards.
#[cfg(any(feature = "faer", feature = "ndarray", feature = "nalgebra"))]
macro_rules! library_blocks {
    ($each:ident) => {
        #[cfg(feature = "faer")]
        {
            let mut wide = ::faer::Mat::<f64>::zeros(17, 17);
            $each(&mut wide);
            $each(&mut wide.as_mut().reverse_rows_mut());
            $each(&mut wide.as_mut().reverse_cols_mut());
            $each(&mut wide.as_mut().transpose_mut().subrows_mut(2, 5));
        }
        #[cfg(feature = "ndarray")]
        {
            use ::ndarray::{s, Array2, ArrayViewMut2, ShapeBuilder};
            let mut wide = Array2::zeros((10, 40));
            $each(&mut *wide.slice_mut(s![1..;2, 3..37;2]));
            $each(&mut *wide.slice_mut(s![1..;-2, 4..38;-2]));
            let long = ONE_PASS + PASS + 3;
            let mut data = vec![0.0; long * 31];
            for strides in [[31, 2], [1, long + 1]] {
                let shape = [long, 15].strides(strides);
                $each(&mut *ArrayViewMut2::from_shape(shape, &mut data).unwrap());
            }
        }
        #[cfg(feature = "nalgebra")]
        {
            let mut wide = ::nalgebra::DMatrix::<f64>::zeros(12, 40);
            $each(&mut ::nalgebra::SMatrix::<f64, 5, 17>::zeros());
            $each(&mut wide.view_mut((1, 2), (5, 17)));
            $each(&mut wide.view_with_steps_mut((1, 2), (5, 17), (1, 1)));
        }
    };
}

#[cfg(any(feature = "faer", feature = "ndarray", feature = "nalgebra"))]
#[test]
fn library_blocks_give_each_column_what_it_gets_alone() {
    fn check<M: MatrixMut<f64> + ?Sized>(block: &mut M) {
        let (rows, count) = (block.rows(), block.columns());
        let filled = columns(rows, count);
        for packing in PACKINGS {
            (filled.iter().enumerate()).for_each(|(c, from)| block.write_column(c, from));
            run(block, packing);
            let mut got = vec![vec![0.0; rows]; count];
            (got.iter_mut().enumerate()).for_each(|(c, to)| block.read_column(c, to));
            assert_eq!(got, expected(&filled), "{rows} by {count}, {packing:?}");
        }
    }
    library_blocks!(check);
}

#[cfg(feature = "faer")]
#[test]
fn entries_between_columns_are_left_alone() {
    let mut wide = ::faer::Mat::<f64>::full(7, 17, 7.0);
    run(&mut wide.as_mut().subrows_mut(0, 5), Packing::exact());
    assert!((0..17).all(|c| wide[(5, c)] == 7.0 && wide[(6, c)] == 7.0));
}
