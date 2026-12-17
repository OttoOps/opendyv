use std::fmt;
use std::sync::Arc;

#[cfg(any(target_os = "linux", test))]
use regex::Regex;
use regex::RegexBuilder;
use serde::{Deserialize, Deserializer, Serialize, de::Error};

use super::PolicyError;

const MAX_PATTERNS: usize = 16;
const MAX_BYTES: usize = 512;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SecretPattern {
    Literal(String),
    Regex(String),
}

struct Compiled {
    pattern: SecretPattern,
    #[cfg(any(target_os = "linux", test))]
    regex: Regex,
}

#[derive(Clone, Default)]
pub struct SecretPatterns(Vec<Arc<Compiled>>);

impl Serialize for SecretPatterns {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|p| &p.pattern))
    }
}

impl fmt::Debug for SecretPatterns {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretPatterns").field("count", &self.0.len()).finish()
    }
}

impl PartialEq for SecretPatterns {
    fn eq(&self, other: &Self) -> bool {
        self.0.iter().map(|p| &p.pattern).eq(other.0.iter().map(|p| &p.pattern))
    }
}

impl Eq for SecretPatterns {}

impl SecretPatterns {
    pub fn entries(&self) -> impl ExactSizeIterator<Item = &SecretPattern> {
        self.0.iter().map(|entry| &entry.pattern)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn extend(&mut self, other: &Self) {
        self.0.extend_from_slice(&other.0);
    }

    pub(super) fn validate(&self) -> Result<(), PolicyError> {
        if self.0.len() > MAX_PATTERNS {
            return Err(PolicyError::TooManySecretPatterns);
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for SecretPatterns {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let patterns = Vec::<SecretPattern>::deserialize(deserializer)
            .map_err(|_| D::Error::custom("expected a list of literal or regex secret patterns"))?;
        Self::try_from(patterns).map_err(D::Error::custom)
    }
}

impl TryFrom<Vec<SecretPattern>> for SecretPatterns {
    type Error = String;

    fn try_from(patterns: Vec<SecretPattern>) -> Result<Self, Self::Error> {
        if patterns.len() > MAX_PATTERNS {
            return Err(PolicyError::TooManySecretPatterns.to_string());
        }
        let mut compiled = Self::default();
        for pattern in patterns {
            let (SecretPattern::Regex(raw) | SecretPattern::Literal(raw)) = &pattern;
            if raw.is_empty() || raw.len() > MAX_BYTES {
                return Err("secret patterns must be 1 to 512 bytes each".to_owned());
            }
            let source = match &pattern {
                SecretPattern::Literal(value) => regex::escape(value),
                SecretPattern::Regex(value) => value.clone(),
            };
            let regex = RegexBuilder::new(&source)
                .nest_limit(32)
                .size_limit(128 * 1024)
                .dfa_size_limit(256 * 1024)
                .build()
                .map_err(|_| "invalid or too complex secret pattern".to_owned())?;
            let hir = regex_syntax::ParserBuilder::new()
                .nest_limit(32)
                .build()
                .parse(&source)
                .map_err(|_| "invalid secret pattern".to_owned())?;
            if hir.properties().minimum_len().is_none_or(|len| len == 0) {
                return Err("secret patterns must not match empty text".to_owned());
            }
            #[cfg(not(any(target_os = "linux", test)))]
            drop(regex);
            compiled.0.push(Arc::new(Compiled {
                pattern,
                #[cfg(any(target_os = "linux", test))]
                regex,
            }));
        }
        Ok(compiled)
    }
}

#[cfg(any(target_os = "linux", test))]
mod scan {
    use super::*;
    use crate::privacy::ProbeError;
    use std::ops::Range;
    use std::sync::LazyLock;

    static PRIVATE_KEY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----").expect("PEM header"));

    #[derive(Debug, PartialEq)]
    pub(in crate::privacy) enum Matches {
        Node,
        Ranges(Vec<Range<i32>>),
    }

    static SIGNATURES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
            r"eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+",
            r"(?i:bearer)[ \t]+[A-Za-z0-9._~+/-]+=*",
            r"(?:sk-|ghp_|github_pat_)[A-Za-z0-9_-]{16,}",
            r"AKIA[A-Z0-9]{16}",
            r"(?i:\b(?:[a-z_][a-z_0-9]*_(?:secret|token|key)|password))[ \t]*=[^\r\n]+",
        ]
        .map(|source| Regex::new(source).expect("built-in secret pattern"))
        .into()
    });

    pub(in crate::privacy) struct Scan<'a> {
        patterns: &'a SecretPatterns,
        remaining: usize,
        nodes: usize,
    }

    impl<'a> Scan<'a> {
        pub(in crate::privacy) fn new(patterns: &'a SecretPatterns) -> Self {
            Self { patterns, remaining: 64 * 1024, nodes: 256 }
        }

        pub(in crate::privacy) fn matches(
            &mut self,
            count: i32,
            read: impl FnOnce() -> Result<String, ProbeError>,
        ) -> Result<Matches, ProbeError> {
            self.nodes = self.nodes.checked_sub(1).ok_or(ProbeError)?;
            let count = usize::try_from(count).map_err(|_| ProbeError)?;
            if count > self.remaining {
                return Err(ProbeError);
            }
            if count == 0 {
                return Ok(Matches::Ranges(Vec::new()));
            }
            let text = read()?;
            self.remaining = self.remaining.checked_sub(text.len()).ok_or(ProbeError)?;
            if text.chars().count() != count {
                return Err(ProbeError);
            }
            if PRIVATE_KEY.is_match(&text) {
                return Ok(Matches::Node);
            }
            let mut hits = Vec::new();
            for regex in SIGNATURES.iter().chain(self.patterns.0.iter().map(|p| &p.regex)) {
                let mut start = 0;
                while let Some(hit) = regex.find_at(&text, start) {
                    if hits.len() == 64 {
                        return Ok(Matches::Node);
                    }
                    if hit.is_empty() {
                        return Err(ProbeError);
                    }
                    hits.push(hit.range());
                    let Some(next) = text[hit.start()..].chars().next() else { break };
                    start = hit.start() + next.len_utf8();
                }
            }
            hits.sort_unstable_by_key(|r| r.start);
            let mut merged: Vec<Range<usize>> = Vec::new();
            for hit in hits {
                if let Some(last) = merged.last_mut()
                    && last.end >= hit.start
                {
                    last.end = last.end.max(hit.end);
                } else {
                    merged.push(hit);
                }
            }
            let mut offset = 0;
            let mut index = 0;
            let mut character = |end| {
                offset += text[index..end].chars().count() as i32;
                index = end;
                offset
            };
            Ok(Matches::Ranges(merged.into_iter().map(|hit| character(hit.start)..character(hit.end)).collect()))
        }
    }
}

#[cfg(any(target_os = "linux", test))]
pub(super) use scan::{Matches, Scan};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::{PrivacyPolicy, ProbeError};
    use serde_json::json;
    use std::ops::Range;

    fn ranges(patterns: &SecretPatterns, text: &str) -> Vec<Range<i32>> {
        let Matches::Ranges(hits) =
            Scan::new(patterns).matches(text.chars().count() as i32, || Ok(text.into())).unwrap()
        else {
            panic!("expected range masking")
        };
        hits
    }

    #[test]
    fn signatures_return_only_character_offsets() {
        let patterns = SecretPatterns::default();
        for text in [
            "eyJfake.example.signature",
            "Bearer a+b/c~d==",
            "sk-proj-synthetic_example",
            "ghp_synthetic_example",
            "github_pat_synthetic_example",
            "AKIA0000000000000000",
            "API_SECRET=example",
            "APP_TOKEN='two words'",
            "MY_KEY = example",
            "PASSWORD=example",
        ] {
            let hits = ranges(&patterns, &format!("文😀 {text}\n"));
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0], 3..3 + text.len() as i32);
        }
        assert!(
            ranges(&patterns, "ask-me ghp_short AKIA eyJdata PASSWORD_HINT=test -----BEGIN PUBLIC KEY-----").is_empty()
        );
    }

    #[test]
    fn complete_and_unterminated_private_keys_cover_the_entire_node() {
        let patterns = SecretPatterns::default();
        for text in [
            "prefix\n-----BEGIN RSA PRIVATE KEY-----\nsynthetic\n-----END RSA PRIVATE KEY-----",
            "-----BEGIN PRIVATE KEY-----\nsynthetic",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
        ] {
            assert_eq!(Scan::new(&patterns).matches(text.len() as i32, || Ok(text.into())), Ok(Matches::Node));
        }
    }

    #[test]
    fn custom_patterns_merge_overlaps_without_shadowing_builtins() {
        let patterns: SecretPatterns = serde_json::from_value(json!([
            {"literal": "a.a"}, {"regex": "文[0-9]{2}"}, {"literal": "Bearer"}
        ]))
        .unwrap();
        assert_eq!(ranges(&patterns, "aba a.a.a 😀文42 Bearer example"), [4..9, 11..14, 15..29]);
    }

    #[test]
    fn pattern_errors_and_policy_debug_do_not_quote_values() {
        let marker = "synthetic-marker";
        for invalid in [
            json!([{"regex":format!("(?={marker})")}]),
            json!([{"regex":format!("{marker}(")}]),
            json!([{"regex":format!("({marker}){{999999}}")}]),
            json!([{"literal":marker.repeat(33)}]),
            json!([{"regex":"x*"}]),
            json!([{"regex":r"\b"}]),
            json!([{"literal":""}]),
            json!([{marker:marker}]),
            json!(vec![json!({"literal":marker}); 17]),
        ] {
            let error = serde_json::from_value::<SecretPatterns>(invalid).unwrap_err();
            assert!(!format!("{error:?} {error}").contains(marker));
            assert!(error.to_string().contains("pattern"));
        }
        let policy: PrivacyPolicy = serde_json::from_value(json!({"secret_patterns":[{"literal": marker}]})).unwrap();
        let result = ranges(&policy.secret_patterns, marker);
        assert_eq!(result.len(), 1);
        assert!(!format!("{policy:?} {result:?} {ProbeError} {ProbeError:?}").contains(marker));
    }

    #[test]
    fn oversized_or_partial_reads_never_return_partial_masks() {
        let patterns = SecretPatterns::default();
        let mut scan = Scan::new(&patterns);
        let mut empty = Scan::new(&patterns);
        for _ in 0..256 {
            assert_eq!(empty.matches(0, || unreachable!()), Ok(Matches::Ranges(Vec::new())));
        }
        assert_eq!(empty.matches(0, || unreachable!()), Err(ProbeError));
        assert_eq!(scan.matches(65537, || unreachable!()), Err(ProbeError));
        assert_eq!(scan.matches(-1, || unreachable!()), Err(ProbeError));
        assert_eq!(scan.matches(4, || Ok("abc".into())), Err(ProbeError));
        assert_eq!(scan.matches(16383, || Ok("😀".repeat(16383))), Ok(Matches::Ranges(Vec::new())));
        assert_eq!(scan.matches(1, || Ok("😀".into())), Err(ProbeError));
    }
}
