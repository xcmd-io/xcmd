//! Unix modes as people write them: octal (`644`, `4755`), as `ls` shows
//! them (`rw-r--r--`), and as changes (`u+x,go-w`, `a=r`).

pub use xcmd_protocol::mode_text as text;

/// The bit for `who` (0 owner, 1 group, 2 others) and `what` (0 read,
/// 1 write, 2 execute).
pub fn bit(who: usize, what: usize) -> u32 {
    1 << (8 - (who * 3 + what))
}

pub const SETUID: u32 = 0o4000;
pub const SETGID: u32 = 0o2000;
pub const STICKY: u32 = 0o1000;

/// `644`, `0644`, `4755`: at most four octal digits.
pub fn parse_octal(s: &str) -> Option<u32> {
    let s = s.trim();
    if s.is_empty() || s.len() > 4 || !s.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return None;
    }
    u32::from_str_radix(s, 8).ok()
}

/// `rw-r--r--`, with `s`/`S` and `t`/`T` for the special bits; a leading
/// type letter (`-rw-r--r--`, `drwxr-xr-x`) is allowed.
pub fn parse_text(s: &str) -> Option<u32> {
    let s = s.trim();
    let s = if s.chars().count() == 10 { &s[s.char_indices().nth(1)?.0..] } else { s };
    let c: Vec<char> = s.chars().collect();
    if c.len() != 9 {
        return None;
    }
    let mut mode = 0;
    for who in 0..3 {
        let (r, w, x) = (c[who * 3], c[who * 3 + 1], c[who * 3 + 2]);
        match r {
            'r' => mode |= bit(who, 0),
            '-' => {}
            _ => return None,
        }
        match w {
            'w' => mode |= bit(who, 1),
            '-' => {}
            _ => return None,
        }
        let special = [SETUID, SETGID, STICKY][who];
        let letter = if who == 2 { 't' } else { 's' };
        match x {
            'x' => mode |= bit(who, 2),
            '-' => {}
            l if l == letter => mode |= bit(who, 2) | special,
            l if l == letter.to_ascii_uppercase() => mode |= special,
            _ => return None,
        }
    }
    Some(mode)
}

/// An exact mode in either form.
pub fn parse(s: &str) -> Option<u32> {
    parse_octal(s).or_else(|| parse_text(s))
}

/// A change like `chmod`'s: `u+x,go-w`, `a=r`, `+x`. Returns (bits to
/// add, bits to remove). `X` and copying from another class (`g=u`) are
/// not supported.
pub fn parse_change(s: &str) -> Option<(u32, u32)> {
    let (mut add, mut remove) = (0u32, 0u32);
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    for clause in s.split(',') {
        let op_at = clause.find(['+', '-', '='])?;
        let (who, rest) = clause.split_at(op_at);
        let classes: Vec<usize> = if who.is_empty() || who == "a" {
            vec![0, 1, 2]
        } else {
            let mut v = Vec::new();
            for c in who.chars() {
                match c {
                    'u' => v.push(0),
                    'g' => v.push(1),
                    'o' => v.push(2),
                    'a' => v.extend([0, 1, 2]),
                    _ => return None,
                }
            }
            v
        };
        let mut chars = rest.chars();
        let op = chars.next()?;
        let mut bits = 0;
        for p in chars {
            for &w in &classes {
                bits |= match p {
                    'r' => bit(w, 0),
                    'w' => bit(w, 1),
                    'x' => bit(w, 2),
                    's' if w == 0 => SETUID,
                    's' if w == 1 => SETGID,
                    's' => 0,
                    't' => STICKY,
                    _ => return None,
                };
            }
        }
        match op {
            '+' => {
                add |= bits;
                remove &= !bits;
            }
            '-' => {
                remove |= bits;
                add &= !bits;
            }
            _ => {
                // `=`: the classes named get exactly these bits.
                let mut all = 0;
                for &w in &classes {
                    all |= bit(w, 0) | bit(w, 1) | bit(w, 2) | [SETUID, SETGID, STICKY][w];
                }
                remove |= all & !bits;
                add = (add & !all) | bits;
            }
        }
    }
    Some((add, remove))
}

/// A change as `chmod` would take it: `u+x,o-w` (empty for none).
pub fn describe_change(add: u32, remove: u32) -> String {
    let mut parts = Vec::new();
    for (sign, bits) in [('+', add), ('-', remove)] {
        // Classes with the same letters are written together (`go-w`).
        let mut groups: Vec<(String, String)> = Vec::new();
        for (who, letter) in ['u', 'g', 'o'].into_iter().enumerate() {
            let mut perms = String::new();
            for (what, p) in ['r', 'w', 'x'].into_iter().enumerate() {
                if bits & bit(who, what) != 0 {
                    perms.push(p);
                }
            }
            let special = [SETUID, SETGID, STICKY][who];
            if bits & special != 0 {
                perms.push(if who == 2 { 't' } else { 's' });
            }
            if perms.is_empty() {
                continue;
            }
            match groups.iter_mut().find(|(_, p)| *p == perms) {
                Some(g) => g.0.push(letter),
                None => groups.push((letter.to_string(), perms)),
            }
        }
        for (who, perms) in groups {
            let who = if who == "ugo" { "a".to_owned() } else { who };
            parts.push(format!("{who}{sign}{perms}"));
        }
    }
    parts.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exact_modes() {
        assert_eq!(parse("644"), Some(0o644));
        assert_eq!(parse("0755"), Some(0o755));
        assert_eq!(parse("4755"), Some(0o4755));
        assert_eq!(parse("rw-r--r--"), Some(0o644));
        assert_eq!(parse("drwxr-xr-x"), Some(0o755));
        assert_eq!(parse("rwsr-xr-T"), Some(0o5754));
        assert_eq!(parse("8"), None);
        assert_eq!(parse("rw-r--r-"), None);
        assert_eq!(parse("rwxrwxrwz"), None);
        for m in [0o644, 0o755, 0o4755, 0o1777, 0o2640, 0o7000] {
            assert_eq!(parse_text(&text(m)), Some(m), "{}", text(m));
        }
    }

    #[test]
    fn parses_and_describes_changes() {
        assert_eq!(parse_change("u+x,o-w"), Some((0o100, 0o002)));
        assert_eq!(parse_change("go-w"), Some((0, 0o022)));
        assert_eq!(parse_change("+x"), Some((0o111, 0)));
        assert_eq!(parse_change("a=r"), Some((0o444, 0o7333)));
        assert_eq!(parse_change("u+s"), Some((0o4000, 0)));
        assert_eq!(parse_change("u+X"), None);
        assert_eq!(parse_change("z+x"), None);
        assert_eq!(describe_change(0o100, 0o002), "u+x,o-w");
        assert_eq!(describe_change(0, 0o022), "go-w");
        assert_eq!(describe_change(0o111, 0), "a+x");
        assert_eq!(describe_change(0o1000, 0), "o+t");
        let (a, r) = parse_change(&describe_change(0o4110, 0o007)).unwrap();
        assert_eq!((a, r), (0o4110, 0o007));
    }
}
