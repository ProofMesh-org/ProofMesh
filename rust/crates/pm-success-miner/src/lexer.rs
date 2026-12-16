//! Minimal Lean 4 lexical utilities: comment/string masking, token extraction,
//! dotted component extraction and camelCase-normalised token text.
//!
//! This is deliberately a lexer, not a parser: it removes comments and string
//! literals while preserving newlines, so line numbers stay aligned with the
//! original source, and it never refuses a file because of unfamiliar syntax.

/// Replace comments and string literals with spaces while preserving newlines.
///
/// * `-- ...` line comments run to the end of the line.
/// * `/- ... -/` block comments nest (doc comments `/-- ... -/` and module doc
///   comments `/-! ... -/` are block comments too).
/// * `"..."` string literals honour backslash escapes.
///
/// The returned string has exactly the same newline structure as `source`.
pub fn strip_comments_and_strings(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < n {
        let c = chars[i];
        if c == '-' && i + 1 < n && chars[i + 1] == '-' {
            out.push(' ');
            out.push(' ');
            i += 2;
            while i < n && chars[i] != '\n' {
                out.push(' ');
                i += 1;
            }
        } else if c == '/' && i + 1 < n && chars[i + 1] == '-' {
            let mut depth = 1usize;
            out.push(' ');
            out.push(' ');
            i += 2;
            while i < n && depth > 0 {
                if chars[i] == '/' && i + 1 < n && chars[i + 1] == '-' {
                    depth += 1;
                    out.push(' ');
                    out.push(' ');
                    i += 2;
                } else if chars[i] == '-' && i + 1 < n && chars[i + 1] == '/' {
                    depth -= 1;
                    out.push(' ');
                    out.push(' ');
                    i += 2;
                } else {
                    out.push(if chars[i] == '\n' { '\n' } else { ' ' });
                    i += 1;
                }
            }
        } else if c == '"' {
            out.push(' ');
            i += 1;
            while i < n {
                if chars[i] == '\\' && i + 1 < n {
                    out.push(' ');
                    out.push(if chars[i + 1] == '\n' { '\n' } else { ' ' });
                    i += 2;
                } else if chars[i] == '"' {
                    out.push(' ');
                    i += 1;
                    break;
                } else {
                    out.push(if chars[i] == '\n' { '\n' } else { ' ' });
                    i += 1;
                }
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '\'' || c == '!' || c == '?'
}

/// Every identifier-like token of `text`, in source order.
pub fn identifiers(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, c) in text.char_indices() {
        if is_ident_char(c) {
            start.get_or_insert(idx);
        } else if let Some(s) = start.take() {
            tokens.push(&text[s..idx]);
        }
    }
    if let Some(s) = start {
        tokens.push(&text[s..]);
    }
    tokens
}

/// Dotted identifier components of `text`, e.g. `Goldbach.GRH` yields
/// `Goldbach`, `GRH` and `hGRH` yields `hGRH`.
pub fn dotted_components(text: &str) -> Vec<String> {
    let mut components = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if is_ident_char(c) {
            cur.push(c);
        } else if c == '.' {
            if !cur.is_empty() {
                components.push(std::mem::take(&mut cur));
            }
        } else if !cur.is_empty() {
            components.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        components.push(cur);
    }
    components
}

/// Lowercase, camelCase/snake_case-normalised text in which every identifier
/// subword is surrounded by single spaces, e.g. `HeathBrown_decomp` becomes
/// ` heath brown decomp `.  Technique and role rules match whole-word phrases
/// such as `" heath brown "` against this text.
#[derive(Debug, Clone, Default)]
pub struct TokenFeatures {
    text: String,
}

impl TokenFeatures {
    pub fn from_text(text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::with_capacity(text.len() + 2);
        out.push(' ');
        let mut in_word = false;
        for (i, &c) in chars.iter().enumerate() {
            let word_char = c.is_alphanumeric() || c == '\'';
            if !word_char {
                if in_word {
                    out.push(' ');
                    in_word = false;
                }
                continue;
            }
            if c == '\'' {
                continue;
            }
            if c.is_uppercase() && in_word {
                let prev = chars[i - 1];
                let next_is_lower = i + 1 < chars.len() && chars[i + 1].is_lowercase();
                if prev.is_lowercase()
                    || prev.is_numeric()
                    || (prev.is_uppercase() && next_is_lower)
                {
                    out.push(' ');
                }
            }
            for lower in c.to_lowercase() {
                out.push(lower);
            }
            in_word = true;
        }
        if !out.ends_with(' ') {
            out.push(' ');
        }
        TokenFeatures { text: out }
    }

    /// True when the whole subword `word` occurs in the normalised text.
    pub fn has_word(&self, word: &str) -> bool {
        let needle = format!(" {word} ");
        self.text.contains(&needle)
    }

    /// True when the adjacent subwords occur.  `pair` may be written with
    /// underscores (`"heath_brown"`) or spaces (`"heath brown"`).
    pub fn has_pair(&self, pair: &str) -> bool {
        let normalized = pair.replace('_', " ");
        let needle = format!(" {normalized} ");
        self.text.contains(&needle)
    }

    pub fn has_any_word(&self, words: &[&str]) -> bool {
        words.iter().any(|w| self.has_word(w))
    }

    pub fn has_any_pair(&self, pairs: &[&str]) -> bool {
        pairs.iter().any(|p| self.has_pair(p))
    }

    pub fn any_word(&self, words: &[&str]) -> bool {
        self.has_any_word(words)
    }

    pub fn any_pair(&self, pairs: &[&str]) -> bool {
        self.has_any_pair(pairs)
    }

    /// Normalised text with leading and trailing spaces.
    pub fn normalized(&self) -> &str {
        &self.text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_nested_comments_and_strings_but_keeps_newlines() {
        let src = "theorem a : True := by\n  -- sorry in a line comment\ntrivial\n/- outer /- nested sorry -/ still -/\ndef s := \"sorry \\\" axiom\"\n-- end";
        let stripped = strip_comments_and_strings(src);
        assert_eq!(stripped.lines().count(), src.lines().count());
        assert!(!stripped.contains("sorry"));
        assert!(!stripped.contains("axiom"));
        assert!(stripped.contains("theorem a : True := by"));
        assert!(stripped.contains("trivial"));
        assert!(stripped.contains("def s"));
    }

    #[test]
    fn splits_camel_case_and_detects_phrases() {
        let features = TokenFeatures::from_text(
            "theorem largeSieveBound (h : HeathBrownDecomp) : True := by\n  exact vaughan_type_i",
        );
        assert!(features.has_word("large"));
        assert!(features.has_word("sieve"));
        assert!(features.has_pair("large_sieve"));
        assert!(features.has_pair("heath_brown"));
        assert!(features.has_word("vaughan"));
        assert!(!features.has_word("abel"));
        assert_eq!(
            TokenFeatures::from_text("largeSieveBound").normalized(),
            " large sieve bound "
        );
        assert!(TokenFeatures::from_text("label table").has_word("label"));
        assert!(!TokenFeatures::from_text("label table").has_word("abel"));
    }

    #[test]
    fn dotted_components_split_namespaces() {
        let components = dotted_components("(hGRH : Goldbach.GRH) (h : RiemannHypothesis)");
        assert!(components.iter().any(|c| c == "GRH"));
        assert!(components.iter().any(|c| c == "RiemannHypothesis"));
        assert!(!components.iter().any(|c| c == "hGRH" && c == "GRH"));
    }
}
