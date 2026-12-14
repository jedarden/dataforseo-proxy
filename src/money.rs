//! Money is integer micro-dollars (`i64`) (plan §6.4).
//!
//! Upstream costs go down to $0.00012 per row and must add up exactly, so
//! no floating point ever touches a money value. Costs arrive as JSON
//! numbers; their **text** is parsed with integer arithmetic and rounded
//! **up** to the next micro-dollar, so a parsed cost never understates what
//! the provider charged. Configuration amounts are plain decimals that must
//! be exactly representable in micro-dollars.
//!
//! Enforced by: a unit test summing 10,000 costs (`tests/money.rs`), and a
//! lint test that rejects `f64` in the ledger module (plan §6.4).

use std::fmt;

/// An amount in US dollars, held as whole micro-dollars (1 µ$ = $0.000001).
/// Non-negative: refunds and credits do not exist in the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MicroUsd(i64);

/// A number with more significant digits than this is refused rather than
/// truncated, so parsing stays exact. DataForSEO costs and configuration
/// amounts never come close.
const MAX_SIGNIFICANT_DIGITS: usize = 38;

/// A parsing or overflow problem with the input text, so an error message
/// can name the offending configuration key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoneyError(pub String);

impl fmt::Display for MoneyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for MoneyError {}

impl MicroUsd {
    /// Zero dollars.
    pub const ZERO: MicroUsd = MicroUsd(0);

    pub const fn from_micro(micro: i64) -> Self {
        MicroUsd(micro)
    }

    /// The whole number of micro-dollars.
    pub const fn as_micro(self) -> i64 {
        self.0
    }

    /// True when the amount is above zero. That is what makes an endpoint a
    /// paid endpoint (plan §4: "Paid request").
    pub const fn is_paid(self) -> bool {
        self.0 > 0
    }

    /// Exact addition; overflow is an error, never a wrap.
    pub fn checked_add(self, other: Self) -> Result<Self, MoneyError> {
        self.0
            .checked_add(other.0)
            .map(MicroUsd)
            .ok_or_else(|| MoneyError("money total overflows 64-bit micro-dollars".to_string()))
    }

    /// Sum a slice exactly, refusing overflow.
    pub fn sum_exact(amounts: &[Self]) -> Result<Self, MoneyError> {
        let mut total = Self::ZERO;
        for amount in amounts {
            total = total.checked_add(*amount)?;
        }
        Ok(total)
    }

    /// Parse a configuration decimal: digits with at most six fractional
    /// digits, no sign, no exponent (`0.05`, `50`, `12.25`). The value must
    /// be exactly representable in micro-dollars — configuration states a
    /// maximum cost, so rounding it would hide the operator's intent.
    pub fn from_config_decimal(text: &str) -> Result<Self, MoneyError> {
        let scanned = scan_json_number(text)?;
        if scanned.negative {
            return Err(MoneyError("must not be negative".to_string()));
        }
        if scanned.exponent.is_some() {
            return Err(MoneyError(
                "must be a plain decimal without an exponent".to_string(),
            ));
        }
        if scanned.fraction_len > 6 {
            return Err(MoneyError(format!(
                "is finer than micro-dollars ({} fractional digits, at most 6)",
                scanned.fraction_len
            )));
        }
        let digits = scanned.digits_as_u128()?;
        let micro = digits
            .checked_mul(10u128.pow((6 - scanned.fraction_len) as u32))
            .ok_or_else(|| MoneyError("is too large".to_string()))?;
        to_micro_usd(micro, text)
    }

    /// Parse the **text of a JSON number** (plan §6.4: "values are parsed
    /// from the JSON number's text and rounded up"). Accepts the full JSON
    /// number grammar, including exponents; rounds up to the next
    /// micro-dollar, so parsing never understates a cost. Negative numbers
    /// are refused: costs are not negative.
    pub fn from_json_number_text(text: &str) -> Result<Self, MoneyError> {
        let scanned = scan_json_number(text)?;
        if scanned.negative {
            return Err(MoneyError("must not be negative".to_string()));
        }
        let digits = scanned.digits_as_u128()?;
        if digits == 0 {
            return Ok(Self::ZERO);
        }
        // value = digits * 10^(exponent - fraction_len) dollars
        // micro = ceil(value * 1e6)
        //       = digits * 10^(exponent - fraction_len + 6)           (when positive)
        //       = ceil(digits / 10^(fraction_len - exponent - 6))     (when negative)
        let shift = scanned.fraction_len as i64 - scanned.exponent.unwrap_or(0) - 6;
        let micro = if shift <= 0 {
            let factor = 10u128
                .checked_pow(u32::try_from(-shift).map_err(|_| too_large(text))?)
                .ok_or_else(|| too_large(text))?;
            digits.checked_mul(factor).ok_or_else(|| too_large(text))?
        } else {
            // Finer than a micro-dollar: round up. A denominator that
            // cannot even be represented means every nonzero digit string
            // rounds up to exactly one micro-dollar.
            if shift > MAX_SIGNIFICANT_DIGITS as i64 {
                1
            } else {
                digits.div_ceil(10u128.pow(shift as u32))
            }
        };
        to_micro_usd(micro, text)
    }

    /// Parse a `serde_json` number by its text. This is how an upstream
    /// `cost` field is converted without ever building a float.
    pub fn from_json_number(number: &serde_json::Number) -> Result<Self, MoneyError> {
        Self::from_json_number_text(&number.to_string())
    }

    /// The amount as a fixed six-decimal dollar string, the form the
    /// `X-DFS-Charge-USD` header uses (plan §14.1): `120` → `0.000120`.
    pub fn to_usd_string(self) -> String {
        let whole = self.0 / 1_000_000;
        let frac = self.0 % 1_000_000;
        format!("{whole}.{frac:06}")
    }
}

impl fmt::Display for MicroUsd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_usd_string())
    }
}

/// `parse()` uses the configuration grammar: plain, exact, at most six
/// fractional digits.
impl std::str::FromStr for MicroUsd {
    type Err = MoneyError;

    fn from_str(text: &str) -> Result<Self, MoneyError> {
        Self::from_config_decimal(text)
    }
}

fn too_large(text: &str) -> MoneyError {
    MoneyError(format!("is too large for exact micro-dollars: {text}"))
}

fn to_micro_usd(micro: u128, text: &str) -> Result<MicroUsd, MoneyError> {
    if micro > i64::MAX as u128 {
        return Err(too_large(text));
    }
    Ok(MicroUsd(micro as i64))
}

/// The parts of a JSON number token: sign, the full digit string (integer
/// and fraction digits concatenated), the fraction length and the exponent.
struct ScannedNumber {
    negative: bool,
    /// Integer digits followed by fraction digits, e.g. `0.00012` →
    /// `"000012"`. Leading zeros are kept here and dropped by the `u128`
    /// conversion.
    digits: String,
    fraction_len: usize,
    exponent: Option<i64>,
}

impl ScannedNumber {
    /// The significant digits as a `u128`. Refuses numbers with more
    /// significant digits than [`MAX_SIGNIFICANT_DIGITS`] instead of
    /// truncating, so arithmetic stays exact.
    fn digits_as_u128(&self) -> Result<u128, MoneyError> {
        let significant = self.digits.trim_start_matches('0');
        let significant = if significant.is_empty() {
            "0"
        } else {
            significant
        };
        if significant.len() > MAX_SIGNIFICANT_DIGITS {
            return Err(MoneyError(format!(
                "has too many digits to parse exactly ({} significant digits, at most {MAX_SIGNIFICANT_DIGITS})",
                significant.len()
            )));
        }
        significant
            .parse::<u128>()
            .map_err(|_| MoneyError("is too large for exact micro-dollars".to_string()))
    }
}

/// Scan the grammar of a JSON number
/// (`-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?`). Anything else —
/// empty input, leading zeros, stray characters, missing digits — is an
/// error, so a wrongly typed configuration value cannot slip through.
fn scan_json_number(text: &str) -> Result<ScannedNumber, MoneyError> {
    let invalid = || MoneyError(format!("is not a decimal number: {text:?}"));
    let mut chars = text.chars().peekable();
    let negative = if chars.peek() == Some(&'-') {
        chars.next();
        true
    } else {
        false
    };

    let mut digits = String::new();
    match chars.peek() {
        Some('0') => {
            digits.push('0');
            chars.next();
            // A second digit directly after a leading zero is invalid JSON.
            if chars.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(invalid());
            }
        }
        Some(c) if c.is_ascii_digit() => {
            while let Some(c) = chars.peek() {
                if c.is_ascii_digit() {
                    digits.push(*c);
                    chars.next();
                } else {
                    break;
                }
            }
        }
        _ => return Err(invalid()),
    }
    let int_len = digits.len();

    let mut fraction_len = 0usize;
    if chars.peek() == Some(&'.') {
        chars.next();
        let mut fraction = 0usize;
        while let Some(c) = chars.peek() {
            if c.is_ascii_digit() {
                digits.push(*c);
                chars.next();
                fraction += 1;
            } else {
                break;
            }
        }
        if fraction == 0 {
            return Err(invalid());
        }
        fraction_len = fraction;
    }

    let mut exponent = None;
    if matches!(chars.peek(), Some('e') | Some('E')) {
        chars.next();
        let mut exp_text = String::new();
        if matches!(chars.peek(), Some('+') | Some('-')) {
            exp_text.push(chars.next().expect("peeked"));
        }
        let mut any = false;
        while let Some(c) = chars.peek() {
            if c.is_ascii_digit() {
                exp_text.push(*c);
                chars.next();
                any = true;
            } else {
                break;
            }
        }
        if !any {
            return Err(invalid());
        }
        let parsed: i64 = exp_text
            .parse()
            .map_err(|_| MoneyError("exponent is out of range".to_string()))?;
        exponent = Some(parsed);
    }

    if chars.next().is_some() {
        return Err(invalid()); // trailing garbage
    }

    // Fraction digits after the integer part must exist for `fraction_len`
    // to be meaningful; an integer-only number has none.
    debug_assert_eq!(digits.len(), int_len + fraction_len);

    Ok(ScannedNumber {
        negative,
        digits,
        fraction_len,
        exponent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(text: &str) -> MicroUsd {
        MicroUsd::from_config_decimal(text).expect("parses")
    }

    fn json(text: &str) -> MicroUsd {
        MicroUsd::from_json_number_text(text).expect("parses")
    }

    #[test]
    fn config_decimals_parse_exactly() {
        assert_eq!(config("0").as_micro(), 0);
        assert_eq!(config("0.05").as_micro(), 50_000);
        assert_eq!(config("50").as_micro(), 50_000_000);
        assert_eq!(config("12.25").as_micro(), 12_250_000);
        assert_eq!(config("0.000001").as_micro(), 1);
        assert_eq!(config("0.00012").as_micro(), 120);
    }

    #[test]
    fn config_decimals_reject_everything_else() {
        for bad in [
            "",
            ".5",
            "0.5.",
            "-1",
            "+1",
            "1e-2",
            "0.0000001",
            "007",
            "00",
            "01.2",
            "0x10",
            "1 2",
            "abc",
            "1.2.3",
            "5.",
            "1_000",
        ] {
            assert!(
                MicroUsd::from_config_decimal(bad).is_err(),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn json_number_text_rounds_up() {
        assert_eq!(json("0.00012").as_micro(), 120);
        assert_eq!(json("0").as_micro(), 0);
        assert_eq!(json("0.0").as_micro(), 0);
        // Finer than a micro-dollar rounds up, never down.
        assert_eq!(json("0.0000001").as_micro(), 1);
        assert_eq!(json("0.0000009999").as_micro(), 1);
        // Exponents.
        assert_eq!(json("1e-7").as_micro(), 1);
        assert_eq!(json("1.2e-4").as_micro(), 120);
        assert_eq!(json("1e2").as_micro(), 100_000_000);
        assert_eq!(json("2.5E1").as_micro(), 25_000_000);
        // The row price the plan names (§6.4) is exact.
        assert_eq!(json("0.00012").as_micro(), 120);
        // A whole-dollar cost with a sub-micro remainder rounds up.
        assert_eq!(json("1.0000005").as_micro(), 1_000_001);
    }

    #[test]
    fn json_number_text_refuses_negatives_and_garbage() {
        for bad in [
            "-0.05", "-1", "NaN", "inf", "1e", "1e+", "1e-", "0x", " 1", "1 ", "", ".5", "+1",
            "1.2e", "e5",
        ] {
            assert!(
                MicroUsd::from_json_number_text(bad).is_err(),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn serde_json_numbers_parse_without_floats() {
        let value: serde_json::Value =
            serde_json::from_str(r#"{"cost": 0.00012, "zero": 0, "big": 1e1}"#)
                .expect("fixture parses");
        let cost = MicroUsd::from_json_number(
            value
                .get("cost")
                .expect("cost")
                .as_number()
                .expect("number"),
        )
        .expect("cost parses");
        assert_eq!(cost.as_micro(), 120);
        let big =
            MicroUsd::from_json_number(value.get("big").expect("big").as_number().expect("number"))
                .expect("big parses");
        assert_eq!(big.as_micro(), 10_000_000);
    }

    #[test]
    fn exact_addition_and_summation() {
        let a = MicroUsd::from_micro(120);
        let b = MicroUsd::from_micro(2_000);
        assert_eq!(a.checked_add(b).expect("fits").as_micro(), 2_120);
        assert_eq!(
            MicroUsd::sum_exact(&[a, b, MicroUsd::ZERO])
                .expect("fits")
                .as_micro(),
            2_120
        );
        let big = MicroUsd::from_micro(i64::MAX);
        assert!(
            big.checked_add(MicroUsd::from_micro(1)).is_err(),
            "overflow is an error"
        );
        assert!(
            MicroUsd::from_json_number_text("1e19").is_err(),
            "beyond i64 micros"
        );
    }

    #[test]
    fn usd_strings_are_six_decimals() {
        assert_eq!(MicroUsd::ZERO.to_usd_string(), "0.000000");
        assert_eq!(MicroUsd::from_micro(120).to_usd_string(), "0.000120");
        assert_eq!(MicroUsd::from_micro(50_000).to_usd_string(), "0.050000");
        assert_eq!(MicroUsd::from_micro(1).to_usd_string(), "0.000001");
        assert_eq!(MicroUsd::from_micro(1_200_000).to_usd_string(), "1.200000");
        assert_eq!(
            MicroUsd::from_micro(50_000_000).to_usd_string(),
            "50.000000"
        );
    }

    #[test]
    fn paid_flag_follows_the_plan_definition() {
        assert!(!MicroUsd::ZERO.is_paid());
        assert!(MicroUsd::from_micro(1).is_paid());
    }
}
