//! Turning the new names of a batch into renames one after another, so that
//! none ever needs to replace an item: a rename waits until its new name
//! has been freed by another, and a cycle (`a`→`b`, `b`→`a`) goes through
//! a temporary name.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, Hasher};

use xcmd_protocol::NameRules;

/// One rename within the folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub from: String,
    pub to: String,
}

impl Step {
    pub fn new(from: impl Into<String>, to: impl Into<String>) -> Step {
        Step { from: from.into(), to: to.into() }
    }
}

/// What temporary names have in them (`.name.xcmd-mr-1a2b3c4d`).
pub const TEMP_MARK: &str = ".xcmd-mr-";

/// How names compare under `rules`.
pub fn key(rules: &NameRules, name: &str) -> String {
    if rules.case_sensitive {
        name.to_owned()
    } else {
        name.to_lowercase()
    }
}

/// Is `name` a temporary name of Multi-rename?
pub fn is_temp(name: &str) -> bool {
    name.starts_with('.') && name.contains(TEMP_MARK)
}

/// The renames `renames` (old name, new name), in an order that works,
/// with temporary names for cycles. Rows come first in the order given, as
/// far as the order allows. The new names must all be different from each
/// other and from `others`, the folder's items not renamed (the preview
/// makes sure of that); else the error says which one is not.
pub fn plan(renames: &[(String, String)], others: &[String], rules: &NameRules) -> Result<Vec<Step>, String> {
    let mut seen: HashSet<String> = others.iter().map(|n| key(rules, n)).collect();
    for (_, new) in renames {
        if !seen.insert(key(rules, new)) {
            return Err(format!("Two items would be named “{new}”"));
        }
    }
    let mut cur: Vec<String> = renames.iter().map(|(old, _)| old.clone()).collect();
    let target_keys: Vec<String> = renames.iter().map(|(_, new)| key(rules, new)).collect();
    // Who holds each name now, among those still to be renamed.
    let mut holder: HashMap<String, usize> = cur.iter().enumerate().map(|(i, n)| (key(rules, n), i)).collect();
    // Who waits for each name.
    let waiting: HashMap<&str, usize> = target_keys.iter().enumerate().map(|(i, k)| (k.as_str(), i)).collect();
    let mut done = vec![false; renames.len()];
    let mut steps = Vec::with_capacity(renames.len());
    let free_for = |holder: &HashMap<String, usize>, i: usize| holder.get(&target_keys[i]).is_none_or(|&h| h == i);
    let mut queue: VecDeque<usize> = (0..renames.len()).filter(|&i| free_for(&holder, i)).collect();
    // Names taken by anything, for temporary names.
    let mut used: HashSet<String> = others.iter().map(|n| key(rules, n)).collect();
    used.extend(holder.keys().cloned());
    used.extend(target_keys.iter().cloned());
    let mut next_cycle = 0;
    let mut salt = 0;
    loop {
        while let Some(i) = queue.pop_front() {
            if done[i] || !free_for(&holder, i) {
                continue;
            }
            let from = std::mem::take(&mut cur[i]);
            let from_key = key(rules, &from);
            if holder.get(&from_key) == Some(&i) {
                holder.remove(&from_key);
            }
            holder.insert(target_keys[i].clone(), i);
            steps.push(Step { from, to: renames[i].1.clone() });
            done[i] = true;
            // The name it left: someone may be waiting for it.
            if let Some(&j) = waiting.get(from_key.as_str()) {
                if !done[j] {
                    queue.push_back(j);
                }
            }
        }
        // All that is left waits in cycles: one of them steps aside.
        while next_cycle < done.len() && done[next_cycle] {
            next_cycle += 1;
        }
        let Some(i) = (next_cycle < done.len()).then_some(next_cycle) else { break };
        let temp = loop {
            let t = temp_name(&cur[i], rules, salt);
            salt += 1;
            if used.insert(key(rules, &t)) {
                break t;
            }
        };
        let from = std::mem::replace(&mut cur[i], temp.clone());
        let from_key = key(rules, &from);
        holder.remove(&from_key);
        holder.insert(key(rules, &temp), i);
        steps.push(Step { from, to: temp });
        if let Some(&j) = waiting.get(from_key.as_str()) {
            queue.push_back(j);
        }
    }
    Ok(steps)
}

/// A temporary name for `name`: hidden on Unix, and within the plugin's
/// longest name.
fn temp_name(name: &str, rules: &NameRules, salt: u64) -> String {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write(name.as_bytes());
    h.write_u64(salt);
    let suffix = format!("{TEMP_MARK}{:08x}", h.finish() as u32);
    let max = rules.max_len.unwrap_or(255).max(suffix.len() + 2);
    let keep = max - suffix.len() - 1;
    let stem: String = name.chars().filter(|c| !rules.forbidden.contains(*c)).take(keep).collect();
    format!(".{stem}{suffix}")
}

/// The steps after `failed` that can't be done once step `failed` was
/// skipped: those waiting for the name it would have freed, and those
/// renaming the item further (a temporary name), and so on.
pub fn dependents(steps: &[Step], failed: usize, rules: &NameRules) -> Vec<usize> {
    let mut out = Vec::new();
    let mut skipped = vec![failed];
    let mut k = 0;
    while k < skipped.len() {
        let s = &steps[skipped[k]];
        let (freed, moved) = (key(rules, &s.from), key(rules, &s.to));
        for (j, step) in steps.iter().enumerate().skip(failed + 1) {
            if out.contains(&j) {
                continue;
            }
            if key(rules, &step.to) == freed || key(rules, &step.from) == moved {
                out.push(j);
                skipped.push(j);
            }
        }
        k += 1;
    }
    out.sort_unstable();
    out
}

/// After a batch stopped (or skipped steps), items may be left under a
/// temporary name. Each goes to its new name if that is free, else back to
/// its old one if that is free; one whose names are both taken stays (the
/// caller reports it). `done`: which steps were done. `names`: the folder's
/// items before the batch.
pub fn recovery(steps: &[Step], done: &[bool], names: &[String], rules: &NameRules) -> (Vec<Step>, Vec<String>) {
    let mut now: HashSet<String> = names.iter().map(|n| key(rules, n)).collect();
    for (s, _) in steps.iter().zip(done).filter(|(_, &d)| d) {
        now.remove(&key(rules, &s.from));
        now.insert(key(rules, &s.to));
    }
    let mut fix = Vec::new();
    let mut stuck = Vec::new();
    for (i, s) in steps.iter().enumerate() {
        if !done[i] || !is_temp(&s.to) || !now.contains(&key(rules, &s.to)) {
            continue;
        }
        // Where it was going (the step that renames the temporary name).
        let target = steps[i + 1..].iter().zip(&done[i + 1..]).find(|(t, _)| t.from == s.to);
        if target.is_some_and(|(_, &d)| d) {
            continue;
        }
        let candidates = target.map(|(t, _)| t.to.clone()).into_iter().chain([s.from.clone()]);
        let mut placed = false;
        for to in candidates {
            if !now.contains(&key(rules, &to)) {
                now.remove(&key(rules, &s.to));
                now.insert(key(rules, &to));
                fix.push(Step { from: s.to.clone(), to });
                placed = true;
                break;
            }
        }
        if !placed {
            stuck.push(s.to.clone());
        }
    }
    (fix, stuck)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(case_sensitive: bool) -> NameRules {
        NameRules { case_sensitive, max_len: Some(40), ..NameRules::basic("/") }
    }

    fn pairs(p: &[(&str, &str)]) -> Vec<(String, String)> {
        p.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    /// Applies `steps` to a folder of `names`, never replacing; the result.
    fn apply(names: &[&str], steps: &[Step], rules: &NameRules) -> Vec<String> {
        let mut folder: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        for s in steps {
            let at = folder.iter().position(|n| *n == s.from).unwrap_or_else(|| panic!("{} is not there", s.from));
            let clash = folder.iter().enumerate().any(|(i, n)| i != at && key(rules, n) == key(rules, &s.to));
            assert!(!clash, "{} → {} would replace an item", s.from, s.to);
            folder[at] = s.to.clone();
        }
        folder.sort();
        folder
    }

    fn check(names: &[&str], renames: &[(&str, &str)], case_sensitive: bool) -> Vec<Step> {
        let r = rules(case_sensitive);
        let renames = pairs(renames);
        let olds: Vec<&str> = renames.iter().map(|(o, _)| o.as_str()).collect();
        let others: Vec<String> = names.iter().filter(|n| !olds.contains(n)).map(|s| s.to_string()).collect();
        let steps = plan(&renames, &others, &r).unwrap();
        let mut expect: Vec<String> = others.clone();
        expect.extend(renames.iter().map(|(_, n)| n.clone()));
        expect.sort();
        assert_eq!(apply(names, &steps, &r), expect);
        steps
    }

    #[test]
    fn simple_and_chains() {
        let s = check(&["a", "b", "x"], &[("a", "a1"), ("b", "b1")], true);
        assert_eq!(s, vec![Step::new("a", "a1"), Step::new("b", "b1")]);
        // b must leave before a can take its name.
        let s = check(&["a", "b", "c"], &[("a", "b"), ("b", "c"), ("c", "d")], true);
        assert_eq!(s, vec![Step::new("c", "d"), Step::new("b", "c"), Step::new("a", "b")]);
    }

    #[test]
    fn cycles_use_a_temporary_name() {
        let s = check(&["a", "b"], &[("a", "b"), ("b", "a")], true);
        assert_eq!(s.len(), 3);
        assert!(is_temp(&s[0].to));
        let s = check(&["1", "2", "3", "4"], &[("1", "2"), ("2", "3"), ("3", "1"), ("4", "5")], true);
        assert_eq!(s.len(), 5);
        // Two separate cycles, and a chain hanging off one.
        check(&["a", "b", "c", "d", "e"], &[("a", "b"), ("b", "a"), ("c", "d"), ("d", "c"), ("e", "a2")], true);
    }

    #[test]
    fn case_only_and_case_insensitive() {
        let s = check(&["a.txt"], &[("a.txt", "A.txt")], false);
        assert_eq!(s, vec![Step::new("a.txt", "A.txt")]);
        // On a case-insensitive plugin a and B swapping case is still a cycle.
        let s = check(&["a", "b"], &[("a", "B"), ("b", "A")], false);
        assert_eq!(s.len(), 3);
        // Case-sensitive: no cycle.
        let s = check(&["a", "b"], &[("a", "B"), ("b", "A")], true);
        assert_eq!(s.len(), 2);
    }

    #[test]
    fn long_chain_is_linear() {
        let n = 50_000;
        let renames: Vec<(String, String)> = (0..n).map(|i| (format!("f{i}"), format!("f{}", i + 1))).collect();
        let started = std::time::Instant::now();
        let steps = plan(&renames, &[], &rules(true)).unwrap();
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
        assert_eq!(steps.len(), n);
        assert_eq!(steps[0], Step::new(format!("f{}", n - 1), format!("f{n}")));
        assert_eq!(steps[n - 1], Step::new("f0", "f1"));
    }

    /// Random batches: applying the plan gives exactly the new names, never
    /// replaces anything, and doesn't touch items not renamed.
    #[test]
    fn random_batches() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..400 {
            let case_sensitive = round % 2 == 0;
            let r = rules(case_sensitive);
            let size = 1 + rnd(12) as usize;
            // Names n0…, some renamed among each other's names, some to new ones.
            let names: Vec<String> = (0..size).map(|i| format!("n{i}")).collect();
            let mut pool: Vec<String> = names.clone();
            pool.extend((0..size).map(|i| format!("{}{i}", if case_sensitive { "x" } else { "N" })));
            let mut renames = Vec::new();
            let mut others = Vec::new();
            for n in &names {
                match rnd(4) {
                    0 => others.push(n.clone()),
                    _ => renames.push((n.clone(), String::new())),
                }
            }
            // New names: distinct, not held by an item not renamed.
            let mut free: Vec<String> = pool.into_iter().filter(|p| !others.iter().any(|o| key(&r, o) == key(&r, p))).collect();
            for (_, new) in renames.iter_mut() {
                let i = rnd(free.len() as u64) as usize;
                *new = free.remove(i);
                let k = key(&r, new);
                free.retain(|f| key(&r, f) != k);
            }
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            let steps = plan(&renames, &others, &r).unwrap();
            let mut expect: Vec<String> = others.clone();
            expect.extend(renames.iter().map(|(_, n)| n.clone()));
            expect.sort();
            assert_eq!(apply(&refs, &steps, &r), expect, "{renames:?}");
            assert!(steps.iter().all(|s| !others.contains(&s.from)));
        }
    }

    #[test]
    fn rotation_of_many() {
        // Every item takes the next one's name: one big cycle.
        let n = 500;
        let names: Vec<String> = (0..n).map(|i| format!("{i}")).collect();
        let renames: Vec<(&str, &str)> = (0..n).map(|i| (names[i].as_str(), names[(i + 1) % n].as_str())).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(check(&refs, &renames, true).len(), n + 1);
    }

    #[test]
    fn refuses_names_used_twice() {
        let r = rules(false);
        assert!(plan(&pairs(&[("a", "x"), ("b", "X")]), &[], &r).is_err());
        assert!(plan(&pairs(&[("a", "x")]), &["X".to_owned()], &r).is_err());
        assert!(plan(&pairs(&[("a", "x"), ("b", "X")]), &[], &rules(true)).is_ok());
    }

    #[test]
    fn temp_names_fit_the_rules() {
        let r = NameRules { max_len: Some(30), forbidden: "/:".into(), ..NameRules::basic("/") };
        let t = temp_name("a very long name: indeed, much longer than thirty", &r, 1);
        assert!(t.chars().count() <= 30, "{t}");
        assert!(r.check(&t).is_ok());
        assert!(is_temp(&t));
    }

    #[test]
    fn skipping_a_step_skips_what_depends_on_it() {
        let r = rules(true);
        let steps = vec![Step::new("c", "d"), Step::new("b", "c"), Step::new("a", "b"), Step::new("x", "y")];
        assert_eq!(dependents(&steps, 0, &r), vec![1, 2]);
        assert_eq!(dependents(&steps, 2, &r), Vec::<usize>::new());
        let cycle = vec![Step::new("a", ".a.xcmd-mr-1"), Step::new("b", "a"), Step::new(".a.xcmd-mr-1", "b")];
        assert_eq!(dependents(&cycle, 0, &r), vec![1, 2]);
        assert_eq!(dependents(&cycle, 1, &r), vec![2]);
    }

    #[test]
    fn recovering_temporary_names() {
        let r = rules(true);
        let t = ".a.xcmd-mr-1".to_string();
        let cycle = vec![Step::new("a", t.clone()), Step::new("b", "a"), Step::new(t.clone(), "b")];
        let names = vec!["a".to_string(), "b".to_string()];
        // Stopped after the first step: back to its old name.
        let (fix, stuck) = recovery(&cycle, &[true, false, false], &names, &r);
        assert_eq!(fix, vec![Step::new(t.clone(), "a")]);
        assert!(stuck.is_empty());
        // After the second: on to its new name.
        let (fix, _) = recovery(&cycle, &[true, true, false], &names, &r);
        assert_eq!(fix, vec![Step::new(t.clone(), "b")]);
        // Done: nothing to do.
        assert!(recovery(&cycle, &[true, true, true], &names, &r).0.is_empty());
        // Both names taken (b failed, something else took a): stays.
        let names3 = vec!["a".to_string(), "b".to_string()];
        let steps = vec![Step::new("a", t.clone()), Step::new("c", "a"), Step::new(t.clone(), "b")];
        let (fix, stuck) = recovery(&steps, &[true, true, false], &[names3, vec!["c".into()]].concat(), &r);
        assert!(fix.is_empty());
        assert_eq!(stuck, vec![t]);
    }
}
