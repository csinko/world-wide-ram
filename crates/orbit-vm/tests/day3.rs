use orbit_lang::compile_source;
use orbit_vm::{
    execute_workspace_stripe, max_elems_per_stripe, pack_workspace_stripe_typed, ElemEncoding,
    MAX_STEPS,
};

#[test]
fn rotated_squares_survive_stripe_boundaries() {
    let (img, _) = compile_source(include_str!("../../../puzzles/day3_p2.orb")).unwrap();
    let enc = ElemEncoding::U8;
    let capacity = max_elems_per_stripe(img.code.len(), enc);

    // A 3x3 forest has four unit squares, an outer square and a diamond.
    // Place the last corner in a one-byte tail, then try a full last stripe.
    let forest = "###\n###\n###";
    for (input, chunk_size) in [
        (forest.to_owned(), capacity),
        (format!("{}{forest}", "...\n".repeat(28)), 61),
        (format!("{}{forest}\n", "...\n".repeat(30)), 66),
    ] {
        let elems: Vec<_> = input.bytes().map(i64::from).collect();
        let chunks = elems.chunks(chunk_size);
        let total = chunks.len();
        let mut stripes = Vec::new();
        for (i, chunk) in chunks.enumerate() {
            let mut stripe = [0; 2048];
            pack_workspace_stripe_typed(
                &mut stripe,
                i as u16,
                total as u16,
                &img.init_regs,
                &img.code,
                chunk,
                None,
                1,
                enc,
            );
            stripes.push(stripe);
        }
        let mut regs = img.init_regs;
        let mut answer = None;
        'laps: for _ in 0..16 {
            for stripe in &mut stripes {
                let step = execute_workspace_stripe(stripe, Some(&regs)).unwrap();
                assert!(step.outcome.steps < MAX_STEPS);
                regs = step.regs;
                if let Some(star) = step.outcome.committed_star {
                    answer = Some(star);
                    break 'laps;
                }
            }
        }
        assert_eq!(answer, Some((6, 6)), "chunk size {chunk_size}");
    }
}
