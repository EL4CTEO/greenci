/// Replaces secrets with `***` before a line is shown or stored.
#[derive(Debug, Clone, Default)]
pub struct Masker {
    /// Longest first, so a secret containing another is hidden whole.
    values: Vec<String>,
}

impl Masker {
    pub fn add(&mut self, value: &str) {
        for part in std::iter::once(value).chain(value.lines()) {
            let part = part.trim_end_matches('\r');
            if !part.is_empty() && !self.values.iter().any(|v| v == part) {
                self.values.push(part.to_string());
            }
        }
        self.values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    }

    pub fn mask(&self, line: &str) -> String {
        let mut out = line.to_string();
        for value in &self.values {
            if out.contains(value.as_str()) {
                out = out.replace(value.as_str(), "***");
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_longest_first_and_each_line() {
        let mut masker = Masker::default();
        masker.add("abc");
        masker.add("abcdef");
        masker.add("");
        masker.add("first\nsecond");
        assert_eq!(masker.mask("x abcdef y abc"), "x *** y ***");
        assert_eq!(masker.mask("only second here"), "only *** here");
        assert_eq!(masker.mask("nothing"), "nothing");
    }
}
