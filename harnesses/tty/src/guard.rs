//! Guards: texts the caller names so an action stops before what they mark, such as a prompt it will answer itself.

/// The guard texts of one request. A text matches anywhere in what it is checked against, ignoring ASCII case, and
/// without the blanks at its end: a row of the screen has none, though a prompt it was copied from may.
#[derive(Clone, Debug, Default)]
pub struct Guards<'a> {
    texts: Vec<&'a str>,
}

impl<'a> Guards<'a> {
    /// Guards for these texts.
    pub fn new(texts: Vec<&'a str>) -> Guards<'a> {
        Guards {
            texts: texts.into_iter().map(str::trim_end).collect(),
        }
    }

    /// Whether there is none.
    pub fn is_empty(&self) -> bool {
        self.texts.is_empty()
    }

    /// The first guard text found in `text`.
    pub fn find(&self, text: &str) -> Option<&'a str> {
        self.texts
            .iter()
            .copied()
            .find(|guard| contains_ignoring_case(text, guard))
    }
}

fn contains_ignoring_case(haystack: &str, needle: &str) -> bool {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    !n.is_empty() && h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guard_matches_anywhere_ignoring_case() {
        let g = Guards::new(vec!["[y/n]", "Password: "]);
        assert_eq!(g.find("Continue? [Y/n] "), Some("[y/n]"));
        assert_eq!(g.find("[sudo] password:"), Some("Password:"));
        assert_eq!(g.find("ok"), None);
        assert!(Guards::default().find("anything").is_none());
    }
}
