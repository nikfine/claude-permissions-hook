//! `Bash(...)` / `PowerShell(...)` rule patterns in Claude Code syntax: `*` is any sequence, trailing ` *` is a
//! word boundary (the bare command matches too), trailing `:*` is the same as ` *`.
//!
//! Speed (docs/design/shadow-review.md#speed-no-caches): patterns and texts are prepared once per hook call
//! (`Pattern`, `Text`), matching rejects by the literal prefix first and needs no table unless the text has holes
//! and every hole value counts (`Holes::Any`).

/// A hole in part text: a non-literal piece (variable, substitution, glob). Value unknown.
pub const HOLE: char = '\u{1}';

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holes {
    /// For `allow`: a hole is covered only by a pattern `*`; the value can be anything, so it is allowed only if
    /// the pattern allows anything.
    Opaque,
    /// For `deny`/`ask`: a hole can turn out to be anything; a match if at least one value fits.
    Any,
}

/// A pattern ready for matching.
#[derive(Clone, Debug)]
pub struct Pattern {
    /// After `:*` → ` *`, lowercase if `ignore_case`.
    full: Vec<char>,
    /// `full` without the trailing ` *`: the bare command and the word boundary.
    stem: Option<Vec<char>>,
    ignore_case: bool,
}

impl Pattern {
    pub fn new(pattern: &str, ignore_case: bool) -> Pattern {
        let mut p = if ignore_case { pattern.trim().to_lowercase() } else { pattern.trim().to_string() };
        if let Some(stem) = p.strip_suffix(":*") {
            p = format!("{stem} *");
        }
        let stem = p.strip_suffix(" *").map(|s| s.chars().collect());
        Pattern { full: p.chars().collect(), stem, ignore_case }
    }

    pub fn matches(&self, text: &Text, holes: Holes) -> bool {
        let t = if self.ignore_case { &text.lower } else { &text.chars };
        let any = holes == Holes::Any && text.has_hole;
        self.stem.as_ref().is_some_and(|s| glob(s, t, holes, any)) || glob(&self.full, t, holes, any)
    }
}

/// Part text ready for matching against many patterns.
#[derive(Clone, Debug)]
pub struct Text {
    chars: Vec<char>,
    lower: Vec<char>,
    has_hole: bool,
}

impl Text {
    pub fn new(text: &str) -> Text {
        Text { chars: text.chars().collect(), lower: text.to_lowercase().chars().collect(), has_hole: text.contains(HOLE) }
    }
}

/// One-off matching; for many pairs prepare `Pattern` and `Text` once.
pub fn matches(pattern: &str, text: &str, holes: Holes, ignore_case: bool) -> bool {
    Pattern::new(pattern, ignore_case).matches(&Text::new(text), holes)
}

/// `any`: the text has holes and each can be any sequence (`Holes::Any`).
fn glob(p: &[char], t: &[char], holes: Holes, any: bool) -> bool {
    // Literal prefix up to the first `*`: most rules fail here. A hole under `Any` can be any length, so the
    // prefix check stops at it.
    for (i, &pc) in p.iter().enumerate() {
        match t.get(i) {
            _ if pc == '*' => break,
            Some(&HOLE) if holes == Holes::Any => break,
            Some(&tc) if tc == pc && tc != HOLE => {}
            _ => return false,
        }
    }
    if any { table(p, t) } else { wildcard(p, t) }
}

/// `*` only in the pattern; a hole in the text equals no pattern character. Greedy, back to the last `*`.
fn wildcard(p: &[char], t: &[char]) -> bool {
    let (mut i, mut j) = (0, 0);
    let mut star: Option<(usize, usize)> = None; // (pattern index after the `*`, text index it resumes from)
    while j < t.len() {
        if p.get(i) == Some(&'*') {
            i += 1;
            star = Some((i, j));
        } else if p.get(i).is_some_and(|&c| c == t[j] && c != HOLE) {
            i += 1;
            j += 1;
        } else if let Some((si, sj)) = star {
            i = si;
            j = sj + 1;
            star = Some((si, j));
        } else {
            return false;
        }
    }
    p[i..].iter().all(|&c| c == '*')
}

/// `*` in the pattern and holes (any sequence) in the text. dp[i][j]: whether `p[i..]` and `t[j..]` match.
fn table(p: &[char], t: &[char]) -> bool {
    let (m, n) = (p.len(), t.len());
    let mut next = vec![false; n + 1]; // row i + 1
    let mut cur = vec![false; n + 1];
    for i in (0..=m).rev() {
        for j in (0..=n).rev() {
            if i == m && j == n {
                cur[j] = true;
                continue;
            }
            let pc = p.get(i).copied();
            let tc = t.get(j).copied();
            let mut r = false;
            if pc == Some('*') {
                r |= next[j];
                if j < n {
                    r |= cur[j + 1];
                }
            }
            if tc == Some(HOLE) {
                r |= cur[j + 1];
                if i < m {
                    r |= next[j];
                }
            }
            if let (Some(a), Some(b)) = (pc, tc)
                && a != '*'
                && b != HOLE
                && a == b
            {
                r |= next[j + 1];
            }
            cur[j] = r;
        }
        std::mem::swap(&mut next, &mut cur);
    }
    next[0]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opaque(p: &str, t: &str) -> bool {
        matches(p, t, Holes::Opaque, false)
    }

    #[test]
    fn exact_and_prefix() {
        assert!(opaque("git pull", "git pull"));
        assert!(!opaque("git pull", "git pull --rebase"));
        assert!(opaque("git pull*", "git pull --rebase"));
        assert!(opaque("git pull*", "git pullx"));
    }

    #[test]
    fn word_boundary() {
        assert!(opaque("ls *", "ls -la"));
        assert!(opaque("ls *", "ls"));
        assert!(!opaque("ls *", "lsof"));
        assert!(opaque("npm run test:*", "npm run test --watch"));
        assert!(opaque("npm run test:*", "npm run test"));
    }

    #[test]
    fn middle_star() {
        assert!(opaque("git * main", "git checkout main"));
        assert!(!opaque("git * main", "git checkout dev"));
    }

    #[test]
    fn holes() {
        let t = format!("git {HOLE}");
        assert!(!opaque("git push*", &t));
        assert!(matches("git push*", &t, Holes::Any, false));
        assert!(opaque("git *", &t));
        assert!(!opaque("git status", &t));
        let rm = format!("rm -rf C:/x/{HOLE}");
        assert!(opaque("rm -rf C:/x/*", &rm));
        assert!(matches("rm -rf C:/x/secret", &rm, Holes::Any, false));
    }

    #[test]
    fn case() {
        assert!(matches("Remove-Item *", "remove-item x", Holes::Opaque, true));
        assert!(!matches("Remove-Item *", "remove-item x", Holes::Opaque, false));
    }

    /// The matcher before the speed-up (full table for every pair): the reference.
    fn reference(pattern: &str, text: &str, holes: Holes, ignore_case: bool) -> bool {
        let norm = |s: &str| if ignore_case { s.to_lowercase() } else { s.to_string() };
        let mut p = norm(pattern.trim());
        let t = norm(text);
        if let Some(stem) = p.strip_suffix(":*") {
            p = format!("{stem} *");
        }
        let glob = |p: &str, t: &str| {
            let p: Vec<char> = p.chars().collect();
            let t: Vec<char> = t.chars().collect();
            let (m, n) = (p.len(), t.len());
            let mut next = vec![false; n + 1];
            let mut cur = vec![false; n + 1];
            for i in (0..=m).rev() {
                for j in (0..=n).rev() {
                    if i == m && j == n {
                        cur[j] = true;
                        continue;
                    }
                    let (pc, tc) = (p.get(i).copied(), t.get(j).copied());
                    let mut r = false;
                    if pc == Some('*') {
                        r |= next[j];
                        if j < n {
                            r |= cur[j + 1];
                        }
                    }
                    if tc == Some(HOLE) && holes == Holes::Any {
                        r |= cur[j + 1];
                        if i < m {
                            r |= next[j];
                        }
                    }
                    if let (Some(a), Some(b)) = (pc, tc)
                        && a != '*'
                        && b != HOLE
                        && a == b
                    {
                        r |= next[j + 1];
                    }
                    cur[j] = r;
                }
                std::mem::swap(&mut next, &mut cur);
            }
            next[0]
        };
        if let Some(stem) = p.strip_suffix(" *")
            && glob(stem, &t)
        {
            return true;
        }
        glob(&p, &t)
    }

    #[test]
    fn same_as_reference() {
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        const P: &[char] = &['a', 'A', 'b', ' ', '*', ':', '-'];
        const T: &[char] = &['a', 'A', 'b', ' ', ':', '-', HOLE];
        let mut checked = 0;
        for _ in 0..200_000 {
            let mut p: String = (0..next(7)).map(|_| P[next(P.len())]).collect();
            match next(4) {
                0 => p.push_str(" *"),
                1 => p.push_str(":*"),
                _ => {}
            }
            let t: String = (0..next(9)).map(|_| T[next(T.len())]).collect();
            for holes in [Holes::Opaque, Holes::Any] {
                for ci in [false, true] {
                    assert_eq!(matches(&p, &t, holes, ci), reference(&p, &t, holes, ci), "{p:?} {t:?} {holes:?} ci={ci}");
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 800_000);
    }
}
