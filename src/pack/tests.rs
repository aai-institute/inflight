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
    let cases = [1, 2, 7, 9, 20].into_iter();
    for (count, packing) in cases.flat_map(|n| PACKINGS.map(|p| (n, p))) {
        let mut slices = columns(5, count);
        let want = expected(&slices);
        run(&mut Columns::new(&mut slices).unwrap(), packing);
        assert_eq!(slices, want, "Columns, {count}, {packing:?}");

        let mut data: Vec<f64> = columns(5, count).concat();
        run(&mut ColumnMajor::new(&mut data, 5).unwrap(), packing);
        assert_eq!(data, want.concat(), "ColumnMajor, {count}, {packing:?}");
    }
    let mut rows: Vec<[f64; 3]> = (0..5)
        .map(|i| [i as f64, (100 + i) as f64, (200 + i) as f64])
        .collect();
    run(&mut rows[..], Packing::exact());
    let want = expected(&columns(5, 3));
    assert!((0..3).all(|c| rows.iter().map(|r| r[c]).eq(want[c].iter().copied())));

    // Wider than a pack: staged through its columns.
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
