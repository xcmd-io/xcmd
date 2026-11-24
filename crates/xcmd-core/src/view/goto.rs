//! What "Go to" (Ctrl+G) is asked for: a line, an offset or a percentage.

/// Where to go.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Place {
    /// A line, from 1.
    Line(u64),
    /// A byte offset.
    Offset(u64),
    /// This far into the file, 0–100.
    Percent(f64),
}

/// Reads what was typed: `1234` (a line; in Hex, a hex offset), `0x4D2` or
/// `#4D2` (an offset), `50%`. Spaces and `_` between digits are allowed
/// (`1 000 000`). `Err`: what to type instead.
pub fn parse(text: &str, hex: bool) -> Result<Place, &'static str> {
    let hint = if hex { "Type an offset (hex), or a percentage" } else { "Type a line number, 0x and an offset, or a percentage" };
    let t: String = text.chars().filter(|c| !c.is_whitespace() && *c != '_').collect();
    if t.is_empty() {
        return Err(hint);
    }
    if let Some(p) = t.strip_suffix('%') {
        let p: f64 = p.replace(',', ".").parse().map_err(|_| hint)?;
        return if (0.0..=100.0).contains(&p) { Ok(Place::Percent(p)) } else { Err("A percentage is 0 to 100") };
    }
    let lower = t.to_ascii_lowercase();
    let hex_digits = lower.strip_prefix("0x").or_else(|| lower.strip_prefix('#')).or(if hex { Some(lower.as_str()) } else { None });
    if let Some(h) = hex_digits {
        return u64::from_str_radix(h, 16).map(Place::Offset).map_err(|_| hint);
    }
    let n: u64 = t.parse().map_err(|_| hint)?;
    Ok(Place::Line(n.max(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_places() {
        assert_eq!(parse("1234", false), Ok(Place::Line(1234)));
        assert_eq!(parse(" 1 000 000 ", false), Ok(Place::Line(1_000_000)));
        assert_eq!(parse("0", false), Ok(Place::Line(1)));
        assert_eq!(parse("0x4D2", false), Ok(Place::Offset(1234)));
        assert_eq!(parse("#ff", false), Ok(Place::Offset(255)));
        assert_eq!(parse("ff", true), Ok(Place::Offset(255)), "in Hex, offsets are hex");
        assert_eq!(parse("1234", true), Ok(Place::Offset(0x1234)));
        assert_eq!(parse("50%", false), Ok(Place::Percent(50.0)));
        assert_eq!(parse("12,5 %", true), Ok(Place::Percent(12.5)));
        assert_eq!(parse("150%", false), Err("A percentage is 0 to 100"));
        assert!(parse("abc", false).is_err());
        assert!(parse("", false).is_err());
        assert!(parse("0xZZ", false).is_err());
    }
}
