//! `artifacts:paths` / `artifacts:exclude` globs, as GitLab's runner reads them
//! (doublestar): `*` and `?` within a path segment, `[abc]`, `[a-z]`, `[!a]`, `{a,b}`,
//! and `**` as a whole segment for any number of segments. Matching is linear in the
//! lengths (no backtracking blow-up), so any pattern is cheap.

/// Alternatives a pattern expands to at most (`{a,b}{c,d}` is four).
const MAX_ALTERNATIVES: usize = 64;

#[derive(Debug, Clone)]
pub struct Pattern {
    alternatives: Vec<Vec<Seg>>,
}

#[derive(Debug, Clone)]
enum Seg {
    /// `**`: any number of segments, none included.
    AnyDepth,
    Name(Vec<Tok>),
}

#[derive(Debug, Clone)]
enum Tok {
    Star,
    Any,
    Lit(char),
    Class { negated: bool, ranges: Vec<(char, char)> },
}

impl Tok {
    fn matches(&self, c: char) -> bool {
        match self {
            Tok::Star => true,
            Tok::Any => true,
            Tok::Lit(l) => *l == c,
            Tok::Class { negated, ranges } => ranges.iter().any(|(a, b)| (*a..=*b).contains(&c)) != *negated,
        }
    }
}

impl Pattern {
    /// `text` relative to the project directory, segments separated by `/` (already
    /// normalised: no `.`, `..` or empty segments). `""` matches only the directory itself.
    /// An error when its braces expand to more than [`MAX_ALTERNATIVES`] patterns (cutting
    /// them would make an `exclude` leave out less than written).
    pub fn new(text: &str) -> Result<Self, String> {
        let alternatives = expand_braces(text)
            .ok_or_else(|| format!("`{text}` has more than {MAX_ALTERNATIVES} `{{…}}` alternatives"))?
            .into_iter()
            .map(|alt| alt.split('/').filter(|s| !s.is_empty()).map(parse_segment).collect())
            .collect();
        Ok(Self { alternatives })
    }

    /// Does the pattern match the path `segments` exactly?
    pub fn matches(&self, segments: &[&str]) -> bool {
        self.alternatives.iter().any(|alt| match_path(alt, segments))
    }

    /// Could it match some path below the directory `segments`? (`false` lets a walk skip it.)
    pub fn may_match_below(&self, segments: &[&str]) -> bool {
        self.alternatives.iter().any(|alt| {
            for (k, name) in segments.iter().enumerate() {
                match alt.get(k) {
                    None => return false,
                    Some(Seg::AnyDepth) => return true,
                    Some(Seg::Name(toks)) if !match_name(toks, name) => return false,
                    Some(Seg::Name(_)) => {}
                }
            }
            alt.len() > segments.len()
        })
    }
}

fn parse_segment(s: &str) -> Seg {
    if s == "**" {
        return Seg::AnyDepth;
    }
    let chars: Vec<char> = s.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => toks.push(Tok::Star),
            '?' => toks.push(Tok::Any),
            '\\' if i + 1 < chars.len() => {
                i += 1;
                toks.push(Tok::Lit(chars[i]));
            }
            '[' => match parse_class(&chars[i..]) {
                Some((tok, len)) => {
                    toks.push(tok);
                    i += len;
                    continue;
                }
                None => toks.push(Tok::Lit('[')),
            },
            c => toks.push(Tok::Lit(c)),
        }
        i += 1;
    }
    Seg::Name(toks)
}

/// `[...]` at the start of `chars`: the token and how many chars it took.
fn parse_class(chars: &[char]) -> Option<(Tok, usize)> {
    let mut i = 1;
    let negated = matches!(chars.get(i), Some('!' | '^'));
    if negated {
        i += 1;
    }
    let mut ranges = Vec::new();
    let mut first = true;
    loop {
        let c = *chars.get(i)?;
        if c == ']' && !first {
            return Some((Tok::Class { negated, ranges }, i + 1));
        }
        first = false;
        let c = if c == '\\' {
            i += 1;
            *chars.get(i)?
        } else {
            c
        };
        if chars.get(i + 1) == Some(&'-') && chars.get(i + 2).is_some_and(|e| *e != ']') {
            ranges.push((c, chars[i + 2]));
            i += 3;
        } else {
            ranges.push((c, c));
            i += 1;
        }
    }
}

/// `{a,b}` alternatives, nested ones too; braces without a comma stay as written.
/// `None` beyond [`MAX_ALTERNATIVES`].
fn expand_braces(text: &str) -> Option<Vec<String>> {
    let mut out = vec![text.to_string()];
    let mut i = 0;
    while i < out.len() {
        match split_first_brace(&out[i]) {
            Some((head, options, tail)) => {
                let expanded: Vec<String> = options.iter().map(|o| format!("{head}{o}{tail}")).collect();
                out.splice(i..=i, expanded);
                if out.len() > MAX_ALTERNATIVES {
                    return None;
                }
            }
            None => i += 1,
        }
    }
    Some(out)
}

/// The first `{…,…}` group of `s` (at the top level): what comes before, its options, after.
fn split_first_brace(s: &str) -> Option<(String, Vec<String>, String)> {
    let chars: Vec<char> = s.chars().collect();
    let mut start = None;
    let mut depth = 0;
    let mut commas = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            '{' => {
                if depth == 0 {
                    start = Some(i);
                    commas.clear();
                }
                depth += 1;
            }
            ',' if depth == 1 => commas.push(i),
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    let open = start.expect("set with depth");
                    if !commas.is_empty() {
                        let mut options = Vec::new();
                        let mut from = open + 1;
                        for &c in commas.iter().chain(std::iter::once(&i)) {
                            options.push(chars[from..c].iter().collect());
                            from = c + 1;
                        }
                        return Some((chars[..open].iter().collect(), options, chars[i + 1..].iter().collect()));
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Wildcard match of one segment: the classic two-pointer algorithm, linear time.
fn match_name(toks: &[Tok], name: &str) -> bool {
    let s: Vec<char> = name.chars().collect();
    let (mut p, mut i) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while i < s.len() {
        if matches!(toks.get(p), Some(Tok::Star)) {
            star = Some((p, i));
            p += 1;
        } else if toks.get(p).is_some_and(|t| t.matches(s[i])) {
            p += 1;
            i += 1;
        } else if let Some((sp, si)) = star {
            p = sp + 1;
            i = si + 1;
            star = Some((sp, si + 1));
        } else {
            return false;
        }
    }
    toks[p..].iter().all(|t| matches!(t, Tok::Star))
}

/// The same algorithm over segments, `**` being the star.
fn match_path(segs: &[Seg], path: &[&str]) -> bool {
    let (mut p, mut i) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while i < path.len() {
        match segs.get(p) {
            Some(Seg::AnyDepth) => {
                star = Some((p, i));
                p += 1;
            }
            Some(Seg::Name(toks)) if match_name(toks, path[i]) => {
                p += 1;
                i += 1;
            }
            _ => match star {
                Some((sp, si)) => {
                    p = sp + 1;
                    i = si + 1;
                    star = Some((sp, si + 1));
                }
                None => return false,
            },
        }
    }
    segs[p..].iter().all(|s| matches!(s, Seg::AnyDepth))
}

#[cfg(test)]
mod tests {
    use super::Pattern;

    fn m(pattern: &str, path: &str) -> bool {
        let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        Pattern::new(pattern).unwrap().matches(&segs)
    }

    #[test]
    fn segments_and_wildcards() {
        assert!(m("plan.tfplan", "plan.tfplan"));
        assert!(!m("plan.tfplan", "x/plan.tfplan"));
        assert!(m("*.tfplan", "plan.tfplan"));
        assert!(!m("*.tfplan", "dir/plan.tfplan"), "* stays within a segment");
        assert!(m("dist", "dist"));
        assert!(m("out/*.json", "out/a.json"));
        assert!(!m("out/*.json", "out/sub/a.json"));
        assert!(m("file-?.txt", "file-1.txt"));
        assert!(!m("file-?.txt", "file-10.txt"));
        assert!(m("[ab]*", "beta"));
        assert!(!m("[!ab]*", "beta"));
        assert!(m("v[0-9].txt", "v7.txt"));
        assert!(!m("v[0-9].txt", "vx.txt"));
        assert!(m("*.{js,css}", "app.css"));
        assert!(m("{dist,build}/**/*.map", "build/a/b/c.map"));
        assert!(!m("*.{js,css}", "app.ts"));
        assert!(m("a\\*b", "a*b"));
        assert!(!m("a\\*b", "axb"));
        assert!(m("[", "["), "an unclosed class is a literal");
        assert!(m("", ""), "the project directory itself");
    }

    #[test]
    fn double_star() {
        assert!(m("**/*.log", "a.log"));
        assert!(m("**/*.log", "x/y/z/a.log"));
        assert!(m("out/**", "out/a"));
        assert!(m("out/**", "out/a/b"));
        assert!(m("out/**/b", "out/b"));
        assert!(m("out/**/b", "out/x/y/b"));
        assert!(!m("out/**/b", "other/b"));
        assert!(m("a**b", "axxb"), "** inside a segment is *");
        assert!(!m("a**b", "a/b"));
        assert!(m("**/**/**/x", "x"));
    }

    #[test]
    fn hard_patterns_stay_fast() {
        let name = "a".repeat(250);
        let start = std::time::Instant::now();
        assert!(!m("*a*a*a*a*a*a*a*a*a*a*a*a*b", &name));
        let path = vec!["a"; 200].join("/");
        assert!(!m("**/a/**/a/**/a/**/a/**/b", &path));
        assert!(start.elapsed().as_millis() < 500);
        // Brace bombs are refused, not expanded forever (nor cut short).
        let bomb = "{a,b}".repeat(30);
        assert!(Pattern::new(&bomb).unwrap_err().contains("more than 64"));
        assert!(Pattern::new(&"{a,b}".repeat(6)).is_ok());
    }

    #[test]
    fn pruning() {
        let below = |pattern: &str, dir: &str| {
            let segs: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
            Pattern::new(pattern).unwrap().may_match_below(&segs)
        };
        assert!(below("out/*.json", "out"));
        assert!(!below("out/*.json", "node_modules"));
        assert!(!below("out/*.json", "out/sub"));
        assert!(below("**/*.json", "node_modules/x"));
        assert!(below("a/**/b", "a/x/y"));
        assert!(!below("plan.tfplan", ".git"));
        assert!(below("{out,dist}/x", "dist"));
    }
}
