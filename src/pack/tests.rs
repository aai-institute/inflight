use super::*;
use dyn_stack::MemBuffer;
use rstest::rstest;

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

pub(super) fn columns(rows: usize, count: usize) -> Vec<Vec<f64>> {
    (0..count)
        .map(|c| (0..rows).map(|i| (c * 100 + i) as f64).collect())
        .collect()
}

fn run<M: MatrixMut<f64> + ?Sized>(block: &mut M, packing: Packing) {
    let need = scratch_for::<f64, _>(block, packing, |_| StackReq::EMPTY);
    let mut buffer = MemBuffer::new(need);
    by_packs(block, packing, MemStack::new(&mut buffer), kernel).unwrap();
}

pub(super) const PACKINGS: [Packing; 3] = [Packing::exact(), Packing::padded(), Packing::even()];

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

/// `block`, filled column by column, comes to what its columns do alone, however it is packed.
fn check<M: MatrixMut<f64> + ?Sized>(block: &mut M) {
    let (rows, count) = (block.rows(), block.columns());
    let filled = columns(rows, count);
    for packing in PACKINGS
        .into_iter()
        .flat_map(|p| [p, p.up_to(1), p.up_to(3), p.up_to(12)])
    {
        (filled.iter().enumerate()).for_each(|(c, from)| block.write_column(c, from));
        run(block, packing);
        let mut got = vec![vec![0.0; rows]; count];
        (got.iter_mut().enumerate()).for_each(|(c, to)| block.read_column(c, to));
        assert_eq!(got, expected(&filled), "{rows} by {count}, {packing:?}");
    }
}

#[rstest]
#[case(5, 1)]
#[case(5, 2)]
#[case(5, 7)]
#[case(5, 9)]
#[case(5, 20)]
#[case::in_several_passes(ONE_PASS + PASS + 3, 15)]
fn every_layout_gives_each_column_what_it_gets_alone(#[case] rows: usize, #[case] count: usize) {
    check(&mut Columns::new(&mut columns(rows, count)).unwrap());
    let mut data = vec![0.0; rows * count];
    check(&mut ColumnMajor::new(&mut data, rows).unwrap());
    check(&mut Opaque(ColumnMajor::new(&mut data, rows).unwrap()));
}

/// One pack, and wider ones: copied in row chunks.
#[test]
fn rows_give_each_column_what_it_gets_alone() {
    check(&mut [[0.0; 3]; 5][..]);
    check(&mut [[0.0; 12]; 5][..]);
    check(&mut [[0.0; 23]; 5][..]);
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
    for packing in PACKINGS.into_iter().flat_map(|p| [p, p.up_to(2)]) {
        // A column alone needs no cell, even where a copied one is padded; no rows need none either.
        let mut data = columns(5, 1).concat();
        let mut one = ColumnMajor::new(&mut data, 5).unwrap();
        by_packs(&mut one, packing, unaligned_empty(&mut buffer), kernel).unwrap();
        assert_eq!(data, expected(&columns(5, 1)).concat());
        // Nor do columns of one row that each run alone.
        let mut row = columns(1, 3).concat();
        let mut block = ColumnMajor::new(&mut row, 1).unwrap();
        by_packs(
            &mut block,
            packing.up_to(1),
            unaligned_empty(&mut buffer),
            kernel,
        )
        .unwrap();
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

/// The first pack's, and a later one's: it holds the first's entries until reset.
#[rstest]
#[case::of_the_first_pack(8)]
#[case::of_a_later_pack(4)]
fn a_spare_column_comes_in_zero(#[case] max_width: usize) {
    fn spare_is_zero<M: MatrixMut<f64> + ?Sized>(block: &mut M, packing: Packing) {
        let mut spare = Vec::new();
        (0..7).for_each(|c| block.write_column(c, &[1.0; 5]));
        let need = scratch_for::<f64, _>(block, packing, |_| StackReq::EMPTY);
        let mut buffer = MemBuffer::new(need);
        let ran = by_packs(block, packing, MemStack::new(&mut buffer), |pack, _| {
            let width = pack.width();
            let data = pack.into_flat();
            spare = data.chunks_exact(width).map(|row| row[width - 1]).collect();
            data.fill(9.0);
            Ok::<(), ()>(())
        });
        ran.unwrap();
        assert_eq!(spare, [0.0; 5]);
    }
    let packing = Packing::padded().up_to(max_width);
    let mut data = vec![0.0; 5 * 7];
    let mut block = ColumnMajor::new(&mut data, 5).unwrap();
    spare_is_zero(&mut block, packing);
    spare_is_zero(&mut Opaque(block), packing);
    spare_is_zero(&mut Columns::new(&mut columns(5, 7)).unwrap(), packing);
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

#[rstest]
fn a_failing_column_of_a_wider_pack_is_not_written(#[values(1, 2)] rows: usize) {
    let mut data = vec![1.0; rows * 3];
    let need = PackMut::<f64>::by_column_scratch(3, rows, StackReq::EMPTY);
    let mut buffer = MemBuffer::new(need);
    let fails = |column: &mut [f64], _: &mut MemStack| {
        column.fill(9.0);
        Err(())
    };
    let ran = PackMut::new(&mut data, 3).by_column(MemStack::new(&mut buffer), fails);
    assert!(ran.is_err());
    assert_eq!(data, vec![1.0; rows * 3]);
}

#[test]
fn a_failing_pack_ends_the_split_and_is_not_written() {
    let (x, mut y) = ([1.0; 5], [0.0; 5]);
    let packing = Packing::exact().up_to(2);
    let need = Pack::<f64>::by_packs_scratch(5, 1, 1, packing, |_| StackReq::EMPTY);
    let mut buffer = MemBuffer::new(need);
    let mut ran = 0;
    let fails_second = |x: Pack<f64>, y: PackMut<f64>, _: &mut MemStack| {
        ran += 1;
        y.into_flat().copy_from_slice(x.as_flat());
        if ran == 2 {
            Err(())
        } else {
            Ok(())
        }
    };
    let stack = MemStack::new(&mut buffer);
    let result = Pack::new(&x, 5).by_packs(PackMut::new(&mut y, 5), packing, stack, fails_second);
    assert_eq!((result, ran, y), (Err(()), 2, [1.0, 1.0, 0.0, 0.0, 0.0]));
}

/// Sized once for a wide pack, a stack serves every narrower one, whatever each width's kernel
/// takes: here one column alone takes the most, but less than a column of the packs.
#[test]
fn a_stack_for_a_wide_pack_serves_every_narrower_one() {
    let need = |width: usize| StackReq::new::<f64>(if width == 1 { 100 } else { 1 });
    for packing in PACKINGS {
        for sized in 9..=33 {
            let scratch = Pack::<f64>::by_packs_scratch(sized, 70, 40, packing, need);
            let mut buffer = MemBuffer::new(scratch);
            for width in 1..=sized {
                let (x, mut y) = (vec![1.0; 70 * width], vec![0.0; 40 * width]);
                let (x, y) = (Pack::new(&x, width), PackMut::new(&mut y, width));
                let ran = x.by_packs(y, packing, MemStack::new(&mut buffer), |x, _, stack| {
                    assert!(stack.can_hold(need(x.width())), "{width} on {sized}'s");
                    Ok::<(), ()>(())
                });
                ran.unwrap();
            }
        }
    }
}

/// Five rows into three, on a stack of just its scratch: each column gets what it gets alone, and a
/// spare one comes in zero.
#[test]
fn packs_split_between_an_input_and_an_output() {
    for packing in PACKINGS.map(|packing| packing.up_to(4)) {
        let scratch =
            |width| Pack::<f64>::by_packs_scratch(width, 5, 3, packing, StackReq::new::<f64>);
        for width in 1..=12 {
            assert_columns_alone(width, 5, 3, scratch, |x, y, stack| {
                let columns = x.width();
                let mut plan = packing.packs(columns);
                x.by_packs(y, packing, stack, |x, y, stack| {
                    let (width, filled) = plan.next().expect("no more packs than the plan");
                    // Padded, a pack of three runs as it is.
                    let k = width.min(columns);
                    assert_eq!((x.width(), x.rows(), y.rows()), (k, 5, 3));
                    let (mut sum, _) = stack.make_with(k, |_| 0.0);
                    for row in x.as_flat().chunks_exact(k) {
                        assert!(row[filled..].iter().all(|&spare| spare == 0.0));
                        sum.iter_mut().zip(row).for_each(|(sum, x)| *sum += x);
                    }
                    for (i, row) in y.into_flat().chunks_exact_mut(k).enumerate() {
                        let sums = row.iter_mut().zip(&*sum);
                        sums.for_each(|(y, sum)| *y = sum * i as f64);
                    }
                    Ok::<(), ()>(())
                })
            });
        }
    }
}

/// A caller's own block.
pub(super) struct Opaque<'a>(pub(super) ColumnMajor<'a, f64>);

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

/// Rows, columns, either with gaps or backwards.
#[cfg(any(feature = "faer", feature = "ndarray", feature = "nalgebra"))]
#[test]
fn library_blocks_give_each_column_what_it_gets_alone() {
    /// Copied from its entries, not column by column.
    fn strided<M: MatrixMut<f64> + ?Sized>(block: &mut M) {
        assert!(matches!(block.layout_mut(), Layout::Strided(_)));
        check(block);
    }
    #[cfg(feature = "faer")]
    {
        let mut wide = ::faer::Mat::<f64>::zeros(17, 17);
        strided(&mut wide);
        strided(&mut wide.as_mut().reverse_rows_mut());
        strided(&mut wide.as_mut().reverse_cols_mut());
        strided(&mut wide.as_mut().transpose_mut().subrows_mut(2, 5));
    }
    #[cfg(feature = "ndarray")]
    {
        use ::ndarray::{s, Array2, ArrayViewMut2, ShapeBuilder};
        let mut wide = Array2::zeros((10, 40));
        strided(&mut *wide.slice_mut(s![1..;2, 3..37;2]));
        strided(&mut *wide.slice_mut(s![1..;-2, 4..38;-2]));
        let long = ONE_PASS + PASS + 3;
        let mut data = vec![0.0; long * 31];
        for strides in [[31, 2], [1, long + 1]] {
            let shape = [long, 15].strides(strides);
            strided(&mut *ArrayViewMut2::from_shape(shape, &mut data).unwrap());
        }
    }
    #[cfg(feature = "nalgebra")]
    {
        let mut wide = ::nalgebra::DMatrix::<f64>::zeros(12, 40);
        strided(&mut ::nalgebra::SMatrix::<f64, 5, 17>::zeros());
        strided(&mut wide.view_mut((1, 2), (5, 17)));
        strided(&mut wide.view_with_steps_mut((1, 2), (5, 17), (1, 1)));
    }
}

#[cfg(feature = "faer")]
#[test]
fn entries_between_columns_are_left_alone() {
    let mut wide = ::faer::Mat::<f64>::full(7, 17, 7.0);
    run(&mut wide.as_mut().subrows_mut(0, 5), Packing::exact());
    assert!((0..17).all(|c| wide[(5, c)] == 7.0 && wide[(6, c)] == 7.0));
}
