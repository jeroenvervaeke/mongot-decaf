use std::time::Duration;

use super::*;

#[test]
fn a_frozen_graph_has_the_links_of_the_moment_it_was_taken_while_rows_join() {
    let points: Vec<(f32, f32)> = (0..30_000_u64).map(|row| (unit(mix(row)), unit(mix(!row)))).collect();
    let point = |row: Row| points.get(index(row)).copied().unwrap_or_default();
    let near = |a: Row, b: Row, _: Precision| {
        let (a, b) = (point(a), point(b));
        -((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2))
    };
    let mut live = Graph::new(8, 32);
    live.extend(6_000, &near, &|_| ());
    let at_start = links(&live);
    let mut joining = live.clone();
    let (mut saves, mut changed_meanwhile) = (0, false);
    std::thread::scope(|scope| {
        let upkeep = scope.spawn(|| joining.extend(points.len(), &near, &|_| ()));
        while !upkeep.is_finished() {
            let unlocked = links(&live);
            std::thread::sleep(Duration::from_millis(2));
            changed_meanwhile |= links(&live) != unlocked;

            let guards = live.hold();
            let at_save = links(&live);
            std::thread::sleep(Duration::from_millis(2));
            let saved = live.copy();
            drop(guards);
            assert_eq!(links(&saved), at_save, "save {saves}");
            saves += 1;
        }
    });
    assert!(saves > 0);
    assert!(changed_meanwhile, "the rows that join change the links of the saved rows while there is no lock");
    assert_ne!(links(&live), at_start);
    assert_eq!(links(&live.frozen()), links(&live));
}

/// The links of every row in every layer, as a graph with `len()` rows sees them.
fn links(graph: &Graph) -> Vec<Vec<Row>> {
    let rows = (0..graph.len()).filter_map(|row| Row::try_from(row).ok());
    rows.flat_map(|row| (0..=graph.top_layer(row)).map(move |layer| graph.neighbours(row, layer).collect())).collect()
}

#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "a random number in [0, 1)")]
fn unit(hash: u64) -> f32 {
    (hash >> 40) as f32 / (1_u64 << 24) as f32
}

/// Several threads that walk together find the nearest rows about as often as one walk does.
#[test]
fn a_walk_on_several_threads_finds_the_nearest_rows_as_one_walk_does() {
    let points: Vec<(f32, f32)> = (0..20_000_u64).map(|row| (unit(mix(row)), unit(mix(!row)))).collect();
    let point = |row: Row| points.get(index(row)).copied().unwrap_or_default();
    let distance = |a: (f32, f32), b: (f32, f32)| -((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2));
    let mut graph = Graph::new(8, 32);
    graph.extend(points.len(), &|a, b, _| distance(point(a), point(b)), &|_| ());
    let (mut alone, mut together) = (0, 0);
    for query in (0..50_u64).map(|seed| (unit(mix((seed + 1) << 40)), unit(mix((seed + 3) << 40)))) {
        let near = |row: Row, _: Precision| distance(query, point(row));
        let mut exact: Vec<Near> = (0..Row::try_from(points.len()).unwrap()).map(|row| Near(near(row, Precision::Full), row)).collect();
        exact.sort_unstable_by(|a, b| b.cmp(a));
        let nearest: Vec<Row> = exact.iter().take(10).map(|near| near.1).collect();
        let hits = |found: Vec<Near>| found.iter().take(10).filter(|near| nearest.contains(&near.1)).count();
        alone += hits(graph.search((10, 40), &near, &|_| (), None));
        together += hits(graph.search_spread((10, 40), 4, &near, &|_| (), None));
    }
    assert!(together + 10 >= alone, "{together} of the nearest on 4 threads, {alone} on one");
    assert!(together >= 450, "{together} of 500");
}

/// A walk finds the same rows on any number of threads, every time. The points are far apart in
/// many dimensions, so the walk is unsure which rows are nearest and the order it goes in matters.
#[test]
fn a_walk_finds_the_same_rows_on_any_number_of_threads() {
    const DIMENSIONS: u64 = 64;
    let coordinates = |seed: u64| (0..DIMENSIONS).map(move |at| unit(mix(seed * DIMENSIONS + at))).collect::<Vec<f32>>();
    let points: Vec<Vec<f32>> = (0..4_000_u64).map(coordinates).collect();
    let point = |row: Row| points.get(index(row)).map_or(&[][..], Vec::as_slice);
    let distance = |a: &[f32], b: &[f32]| -a.iter().zip(b).map(|(a, b)| (a - b).powi(2)).sum::<f32>();
    let mut graph = Graph::new(8, 32);
    graph.extend(points.len(), &|a, b, _| distance(point(a), point(b)), &|_| ());
    for seed in 0..10_u64 {
        let query = coordinates(1_000_000 + seed);
        let near = |row: Row, _: Precision| distance(&query, point(row));
        let on_one = graph.search_spread((10, 100), 1, &near, &|_| (), None);
        for threads in [2, 4, 8] {
            for time in 0..3 {
                let found = graph.search_spread((10, 100), threads, &near, &|_| (), None);
                assert_eq!(found, on_one, "query {seed} on {threads} threads, time {time}");
            }
        }
    }
}

/// Links chosen again from what was chosen before, with new candidates among them, are those that
/// a choice from scratch makes, for points so close that many are not diverse.
#[rstest::rstest]
fn links_chosen_again_are_those_chosen_from_scratch(#[values(1, 2, 5)] added: Row) {
    for seed in 0..300_u64 {
        let point = |row: Row| (unit(mix(u64::from(row) ^ seed << 20)), unit(mix(!u64::from(row) ^ seed << 20)));
        let near = |a: Row, b: Row| -((point(a).0 - point(b).0).powi(2) + (point(a).1 - point(b).1).powi(2));
        let base = 1_000;
        let by_nearness = |rows: &mut Vec<Near>| rows.sort_unstable_by(|a, b| b.cmp(a));
        let mut candidates: Vec<Near> = (0..40).map(|row| Near(near(base, row), row)).collect();
        by_nearness(&mut candidates);
        let (kept, chosen) = diverse_again(&candidates, &[], 16, &near);
        let mut again: Vec<(Near, Option<bool>)> = kept.iter().enumerate().map(|(at, link)| (*link, Some(at < chosen))).collect();
        again.extend((100..100 + added).map(|row| (Near(near(base, row), row), None)));
        again.sort_unstable_by_key(|link| Reverse(link.0));
        let (links, known): (Vec<Near>, Vec<Option<bool>>) = again.into_iter().unzip();
        assert_eq!(diverse_again(&links, &known, 16, &near), diverse_again(&links, &[], 16, &near), "seed {seed}");
    }
}

/// A copy, which is what is saved, has the lists as before the selection was kept with them.
#[test]
fn a_copy_of_the_links_leaves_the_selection_out() {
    let points: Vec<(f32, f32)> = (0..8_000_u64).map(|row| (unit(mix(row)), unit(mix(!row)))).collect();
    let point = |row: Row| points.get(index(row)).copied().unwrap_or_default();
    let mut graph = Graph::new(8, 32);
    graph.extend(points.len(), &|a, b, _| -((point(a).0 - point(b).0).powi(2) + (point(a).1 - point(b).1).powi(2)), &|_| ());
    let heads = |graph: &Graph| {
        (0..graph.len())
            .filter_map(|row| graph.list(Row::try_from(row).ok()?, 0).first().map(|head| head.load(Ordering::Relaxed)))
            .collect::<Vec<_>>()
    };
    assert!(heads(&graph).iter().any(|head| *head > u32::from(u16::MAX)), "the live graph keeps selections");
    assert!(heads(&graph.frozen()).iter().all(|head| *head <= 2 * 8), "a copy has only lengths");
}

#[test]
fn keys_order_rows_as_their_distances_and_numbers_do() {
    let values = [f32::NEG_INFINITY, -1.5, -0.0, 0.0, f32::MIN_POSITIVE, 0.25, 7.0, f32::INFINITY, f32::NAN, -f32::NAN];
    let nears: Vec<Near> = values.iter().flat_map(|near| [0, 1, Row::MAX].map(|row| Near(*near, row))).collect();
    for (a, b) in nears.iter().flat_map(|a| nears.iter().map(move |b| (a, b))) {
        assert_eq!(Key::from(*a).cmp(&Key::from(*b)), a.cmp(b), "{a:?} {b:?}");
        assert_eq!(Near::from(Key::from(*a)).0.to_bits(), a.0.to_bits());
        assert_eq!(Near::from(Key::from(*a)).1, a.1);
    }
}
