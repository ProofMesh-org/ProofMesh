use std::collections::{HashMap, HashSet};

// Keep token boundaries (f x is not fx), string literals and quoted names.
// Only erase a declaration's name, comments and redundant outer grouping.
pub(super) fn tokens(mut s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    while let Some(c) = s.chars().next() {
        if c.is_whitespace() {
            s = s.trim_start();
            continue;
        }
        if s.starts_with("--") {
            s = s.split_once('\n').map_or("", |(_, tail)| tail);
            continue;
        }
        if let Some(rest) = s.strip_prefix("/-") {
            s = rest.chars().next().map_or("", |c| &rest[c.len_utf8()..]);
            let mut depth = 1;
            while depth > 0 && !s.is_empty() {
                if let Some(rest) = s.strip_prefix("/-") {
                    depth += 1;
                    s = rest;
                } else if let Some(rest) = s.strip_prefix("-/") {
                    depth -= 1;
                    s = rest;
                } else {
                    s = &s[s.chars().next().unwrap().len_utf8()..];
                }
            }
            continue;
        }
        let word = |x: char| x.is_alphanumeric() || matches!(x, '_' | '\'' | '?' | '!');
        let mut len = c.len_utf8();
        if c == '"' || c == '«' {
            let mut escaped = false;
            for x in s[len..].chars() {
                len += x.len_utf8();
                if !escaped && ((c == '"' && x == '"') || (c == '«' && x == '»')) {
                    break;
                }
                escaped = !escaped && x == '\\';
            }
        } else if word(c) {
            len = s.find(|x| !word(x)).unwrap_or(s.len());
        }
        out.push(&s[..len]);
        s = &s[len..];
    }
    let mut t = out.as_slice();
    if matches!(t.first(), Some(&"theorem" | &"lemma" | &"example")) {
        t = &t[1..];
        if out[0] != "example" && !t.is_empty() {
            t = &t[1..];
            while t.len() >= 2 && t[0] == "." {
                t = &t[2..];
            }
        }
        if t.first() == Some(&":") {
            t = &t[1..];
        }
    }
    // Count enclosing pairs in one pass, including heavily nested inputs.
    let left = t.iter().take_while(|&&x| x == "(").count();
    let right = t.iter().rev().take_while(|&&x| x == ")").count();
    let mut depth = left;
    let mut wrappers = left.min(right);
    for tok in &t[left..t.len() - right] {
        match *tok {
            "(" => depth += 1,
            ")" => depth = depth.saturating_sub(1),
            _ => {}
        }
        wrappers = wrappers.min(depth);
    }
    if depth != right {
        wrappers = 0;
    }
    t[wrappers..t.len() - wrappers].to_vec()
}

// Conservative syntactic shape: rename simple binders and single-letter variables consistently.
// Do not abstract numerals, qualified names, operators or arbitrary constants.
pub(super) fn shape(s: &str) -> Vec<String> {
    let t = tokens(s);
    let binders: HashSet<_> = t
        .windows(3)
        .enumerate()
        .filter(|(i, w)| {
            // A typed term such as (0 : ℕ) or (pi : ℝ) is not a binder.
            w[2] == ":"
                && w[1].starts_with(char::is_lowercase)
                && match w[0] {
                    "∀" | "∃" => true,
                    "(" | "{" => {
                        (*i == 0 || matches!(t[*i - 1], "∀" | "∃" | ")" | "}"))
                            && matches!(t.get(*i + 4), Some(&")" | &"}"))
                            && matches!(t.get(*i + 5), Some(&":" | &"," | &"(" | &"{" | &"→"))
                    }
                    _ => false,
                }
                && w[1]
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '\'' | '?' | '!'))
        })
        .map(|(_, w)| w[1])
        .collect();
    let mut vars = HashMap::new();
    t.iter()
        .enumerate()
        .map(|(i, &x)| {
            if (binders.contains(x) || x.len() == 1 && x.as_bytes()[0].is_ascii_lowercase())
                && (i == 0 || t[i - 1] != ".")
                && t.get(i + 1) != Some(&".")
            {
                let next = vars.len();
                format!("#{}", vars.entry(x).or_insert(next))
            } else {
                x.to_owned()
            }
        })
        .collect()
}
