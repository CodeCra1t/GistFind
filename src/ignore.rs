use std::borrow::Cow;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

/// Name of the ignore file, looked up in the root of the scanned folder.
pub const IGNORE_FILE_NAME: &str = ".gistignore";
const MAX_IGNORE_RULES: usize = 4096;
const MAX_IGNORE_RULE_BYTES: usize = 1024;
const MAX_IGNORE_FILE_BYTES: usize = 1_000_000;

/// One line of a `.gistignore` file.
struct Rule {
    /// Pattern without the leading `!`, trailing `/` or leading `/`.
    pattern: String,
    /// `!pattern` re-includes something an earlier rule excluded.
    negated: bool,
    /// `pattern/` only matches directories.
    dir_only: bool,
    /// Patterns with a `/` are matched against the path relative to the
    /// scan root. Others are matched against the bare file or folder name.
    anchored: bool,
}

#[derive(Default)]
pub struct IgnoreRules {
    rules: Vec<Rule>,
}

impl IgnoreRules {
    /// Reads `.gistignore` from `root`. A missing file means no rules.
    pub fn load(root: &Path) -> std::io::Result<Self> {
        let path = root.join(IGNORE_FILE_NAME);
        let invalid = || {
            std::io::Error::new(
                ErrorKind::InvalidData,
                format!("Invalid or excessive rules in {}", path.display()),
            )
        };
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
            Ok(m) if !m.is_file() || crate::is_symlink_path(&path) => return Err(invalid()),
            _ => {}
        }
        let mut text = String::new();
        crate::scanner::open_input(&path)?
            .take(MAX_IGNORE_FILE_BYTES as u64 + 1)
            .read_to_string(&mut text)?;
        if text.len() > MAX_IGNORE_FILE_BYTES {
            return Err(invalid());
        }
        let mut rules = Vec::new();
        for line in text.trim_start_matches('\u{feff}').lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if rules.len() >= MAX_IGNORE_RULES
                || line.len() > MAX_IGNORE_RULE_BYTES
                || line.contains(['\0', '\\'])
            {
                return Err(invalid());
            }
            rules.push(Rule::parse(line).ok_or_else(invalid)?);
        }
        Ok(Self { rules })
    }
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// `relative` is the path below the directory containing this `.gistignore`,
    /// using `/` as separator. Returns `Some(true)` if excluded, `Some(false)`
    /// if explicitly re-included, or `None` if no rule matched.
    pub fn match_override(&self, relative: &str, is_dir: bool) -> Option<bool> {
        let name = relative.rsplit('/').next().unwrap_or(relative);
        let mut matched: Option<bool> = None;

        #[cfg(windows)]
        let name_cmp: Cow<'_, str> = Cow::Owned(name.to_lowercase());
        #[cfg(not(windows))]
        let name_cmp: Cow<'_, str> = Cow::Borrowed(name);

        #[cfg(windows)]
        let rel_cmp: Cow<'_, str> = Cow::Owned(relative.to_lowercase());
        #[cfg(not(windows))]
        let rel_cmp: Cow<'_, str> = Cow::Borrowed(relative);

        for rule in &self.rules {
            if rule.dir_only && !is_dir {
                continue;
            }
            let subject = if rule.anchored { &rel_cmp } else { &name_cmp };
            if glob_match(&rule.pattern, subject) {
                matched = Some(!rule.negated);
            }
        }
        matched
    }

    /// `relative` is the path below the scan root, using `/` as separator.
    /// Later rules override earlier ones, as in `.gitignore`.
    #[cfg(test)]
    pub fn is_ignored(&self, relative: &str, is_dir: bool) -> bool {
        self.match_override(relative, is_dir).unwrap_or(false)
    }
}

impl Rule {
    fn parse(line: &str) -> Option<Rule> {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.len() > MAX_IGNORE_RULE_BYTES {
            return None;
        }

        let (negated, line) = match line.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let dir_only = line.ends_with('/');
        let line = line.trim_end_matches('/');
        // A `/` anywhere (including a leading one) anchors the pattern to the root.
        let anchored = line.contains('/');
        let raw_pattern = line.trim_start_matches('/');
        #[cfg(windows)]
        let pattern = raw_pattern.to_lowercase();
        #[cfg(not(windows))]
        let pattern = raw_pattern.to_string();

        if pattern.is_empty() {
            return None;
        }
        Some(Rule {
            pattern,
            negated,
            dir_only,
            anchored,
        })
    }
}

/// Wildcards count Unicode scalar values.
fn glob_match(pattern: &str, text: &str) -> bool {
    if !pattern.contains(['*', '?']) {
        return pattern == text;
    }
    let pattern: Vec<_> = pattern.chars().collect();
    let text: Vec<_> = text.chars().collect();
    let mut previous = vec![false; text.len() + 1];
    previous[0] = true;
    let mut pattern_pos = 0;

    while pattern_pos < pattern.len() {
        let mut current = vec![false; text.len() + 1];
        let token = pattern[pattern_pos];

        if token == '*' {
            let is_double_star = pattern.get(pattern_pos + 1) == Some(&'*');
            let is_double_star_slash = is_double_star && pattern.get(pattern_pos + 2) == Some(&'/');
            pattern_pos += if is_double_star_slash {
                3
            } else if is_double_star {
                2
            } else {
                1
            };

            if is_double_star_slash {
                // `**/` matches zero directories (stay at current position) or
                // one or more complete directories (end immediately after `/`).
                let mut seen_prev = previous[0];
                current[0] = previous[0];
                for text_pos in 1..=text.len() {
                    current[text_pos] =
                        previous[text_pos] || (seen_prev && text[text_pos - 1] == '/');
                    seen_prev |= previous[text_pos];
                }
            } else {
                current[0] = previous[0];
                for text_pos in 1..=text.len() {
                    current[text_pos] = previous[text_pos]
                        || (current[text_pos - 1] && (is_double_star || text[text_pos - 1] != '/'));
                }
            }
        } else {
            pattern_pos += 1;
            for text_pos in 1..=text.len() {
                current[text_pos] = previous[text_pos - 1]
                    && if token == '?' {
                        text[text_pos - 1] != '/'
                    } else {
                        token == text[text_pos - 1]
                    };
            }
        }

        previous = current;
    }

    previous[text.len()]
}

#[cfg(test)]
mod tests {
    use super::glob_match;

    fn m(p: &str, t: &str) -> bool {
        glob_match(p, t)
    }

    #[test]
    fn unicode_question() {
        assert!(m("?.txt", "я.txt"));
        assert!(!m("?.txt", "яя.txt"))
    }
    #[test]
    fn star_does_not_cross_slash() {
        assert!(m("*.log", "app.log"));
        assert!(!m("*.log", "logs/app.log"));
        assert!(m("a*", "abc"));
    }

    #[test]
    fn double_star_crosses_slash() {
        assert!(m("**/*.tmp", "a/b/c.tmp"));
        assert!(m("**/*.tmp", "c.tmp"));
        assert!(m("docs/**", "docs/x/y.md"));
        assert!(m("**/test.rs", "test.rs"));
        assert!(m("**/test.rs", "a/b/test.rs"));
        assert!(!m("**/test.rs", "mytest.rs"));
        assert!(!m("**/test.rs", "a/mytest.rs"));
        assert!(m("a/**/b", "a/b"));
        assert!(m("a/**/b", "a/x/y/b"));
        assert!(!m("a/**/b", "a/xb"));
    }

    #[test]
    fn question_mark_matches_one_char() {
        assert!(m("a?c", "abc"));
        assert!(!m("a?c", "ac"));
        assert!(!m("a?c", "a/c"));
    }

    #[test]
    fn rules_parse_and_apply() {
        use super::{IgnoreRules, Rule};
        let rules = IgnoreRules {
            rules: [
                "node_modules/",
                "*.log",
                "!keep.log",
                "/drafts",
                "# comment",
                "",
            ]
            .iter()
            .filter_map(|l| Rule::parse(l))
            .collect(),
        };
        assert!(rules.is_ignored("node_modules", true));
        assert!(!rules.is_ignored("node_modules", false));
        assert!(rules.is_ignored("x/app.log", false));
        assert!(!rules.is_ignored("x/keep.log", false));
        assert!(rules.is_ignored("drafts", true));
        assert!(!rules.is_ignored("sub/drafts", true));
    }

    #[test]
    fn many_wildcards_do_not_cause_exponential_matching() {
        let pattern = format!("{}z", "*a".repeat(24));
        assert!(!m(&pattern, &"a".repeat(48)));
    }

    #[test]
    fn oversized_ignore_file_is_rejected_without_loading_it_all() {
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "gistfind-ignore-limit-test-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join(super::IGNORE_FILE_NAME),
            vec![b'a'; super::MAX_IGNORE_FILE_BYTES + 1],
        )
        .unwrap();

        let rules = super::IgnoreRules::load(&root);
        assert!(rules.is_err());

        fs::remove_dir_all(root).unwrap();
    }
}
