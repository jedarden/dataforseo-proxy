//! Money exactness (plan §6.4): micro-dollar values parsed from JSON number
//! text round up and add exactly; the ledger module never touches `f64`.

use dataforseo_proxy::money::MicroUsd;

/// A tiny deterministic PRNG (splitmix64) so the property below is stable
/// across runs without a dependency.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A micro-dollar amount in [0, limit).
    fn below(&mut self, limit: i64) -> i64 {
        (self.next() % limit as u64) as i64
    }
}

/// The decimal text of a micro-dollar amount, as a provider would send it.
fn micro_to_json_text(micro: i64) -> String {
    if micro % 1_000_000 == 0 {
        return format!("{}", micro / 1_000_000);
    }
    if micro > 1_000_000 && micro % 1_000 == 0 {
        return format!("{}.{:03}", micro / 1_000_000, micro % 1_000_000 / 1_000);
    }
    format!("{}.{:06}", micro / 1_000_000, micro % 1_000_000)
}

/// Plan §6.4, enforced: summing 10,000 parsed costs is exact — no drift, no
/// rounding beyond the documented round-up at parse time.
#[test]
fn summing_10_000_costs_is_exact() {
    // 10,000 rows at the plan's row price of $0.00012 cost exactly $1.20.
    let per_row = MicroUsd::from_json_number_text("0.00012").expect("parses");
    assert_eq!(per_row.as_micro(), 120);
    let amounts: Vec<MicroUsd> = std::iter::repeat_n(per_row, 10_000).collect();
    let total = MicroUsd::sum_exact(&amounts).expect("10,000 rows sum");
    assert_eq!(total.as_micro(), 1_200_000);
    assert_eq!(total.to_usd_string(), "1.200000");

    // A mixed ledger: 10,000 distinct parsed values still sum exactly.
    let mut rng = SplitMix64(0xDF53_76F9_E626_0001);
    let mut amounts = Vec::with_capacity(10_000);
    let mut expected_micro: i128 = 0;
    for _ in 0..10_000 {
        let micro = rng.below(150_000); // every first-list endpoint costs under $0.15
        let text = micro_to_json_text(micro);
        let parsed = MicroUsd::from_json_number_text(&text).expect("parses");
        assert_eq!(parsed.as_micro(), micro, "round trip of {text}");
        expected_micro += micro as i128;
        amounts.push(parsed);
    }
    let total = MicroUsd::sum_exact(&amounts).expect("sums exactly");
    assert_eq!(
        total.as_micro() as i128,
        expected_micro,
        "the parsed sum equals the integer sum, exactly"
    );
}

/// Parsing rounds up, never down, for values finer than a micro-dollar.
#[test]
fn parsing_10_000_finer_than_micro_values_rounds_up() {
    let mut rng = SplitMix64(0x0BEE_F000_0002_0001);
    let mut total = MicroUsd::ZERO;
    let mut expected: i128 = 0;
    for _ in 0..10_000 {
        // Six zeros and then a 1–3 digit tail: 7 to 9 fractional digits,
        // so the value is a fraction of one micro-dollar.
        let tail = rng.next() % 999 + 1;
        let text = format!("0.000000{tail}");
        let parsed = MicroUsd::from_json_number_text(&text).expect("parses");
        assert_eq!(parsed.as_micro(), 1, "{text} rounds up to one micro");
        total = total.checked_add(parsed).expect("fits");
        expected += 1;
    }
    assert_eq!(total.as_micro() as i128, expected);
}

#[test]
fn ledger_module_never_uses_f64() {
    // Plan §6.4: "a lint test that rejects f64 in ledger". Money is integer
    // micro-dollars; float in the ledger would break exact budgets.
    //
    // The source is embedded at compile time with include_str!, whose path is
    // relative to this file. A runtime read through CARGO_MANIFEST_DIR would
    // break in the /build/<repo> shared-target-dir model: cargo reuses a test
    // binary compiled from another checkout of the same package (a
    // `git archive` extraction, for instance) without noticing that the
    // manifest directory moved, and the baked path then no longer exists.
    let source = include_str!("../src/ledger.rs");
    assert!(
        !source.contains("f64"),
        "src/ledger.rs must not use f64; money is integer micro-dollars"
    );
    assert!(
        !source.contains("f32"),
        "src/ledger.rs must not use f32 either"
    );
}
