pub(super) fn distinct_lines(base: &[u8], left: &[u8], right: &[u8]) -> Option<Vec<u8>> {
    let merged = crate::resolve::distinct_lines(base, left, right)?;
    if !base.ends_with(b"\n") {
        // The resolver compares LF-inclusive slices. Only the last line can
        // hide a duplicate or move. Every accepted substitution appears in
        // merged, so scan its prefix rather than indexing both inputs again.
        let mut old = base.split(|b| *b == b'\n');
        let mut new = merged.split(|b| *b == b'\n');
        let old_last = old.next_back()?;
        let new_last = new.next_back()?;
        if old.any(|line| line == old_last || line == new_last) || new.any(|line| line == old_last)
        {
            return None;
        }
    }
    Some(merged)
}

#[cfg(test)]
mod tests {
    use super::distinct_lines;

    #[test]
    fn disjoint_edits_preserve_bytes_and_final_lf() {
        for suffix in ["", "\n"] {
            let text = |s: &str| format!("{s}{suffix}").into_bytes();
            assert_eq!(
                distinct_lines(&text("a\nb"), &text("é\tb\nb"), &text("a\ny")),
                Some(text("é\tb\ny"))
            );
        }
    }

    #[test]
    fn missing_lf_cannot_hide_duplicates_or_moves() {
        assert_eq!(distinct_lines(b"a\na", b"a\nx", b"y\na"), None);
        assert_eq!(distinct_lines(b"a\nb", b"b\nb", b"a\nx"), None);
        assert_eq!(distinct_lines(b"a\nb", b"x\nb", b"a\na"), None);
    }

    #[test]
    fn retains_resolver_guards() {
        assert_eq!(distinct_lines(b"a\nb", b"x\nb\n", b"a\ny"), None);
        assert_eq!(distinct_lines(b"a\nb", b"\0\nb", b"a\ny"), None);
        let oversized = vec![b'x'; 1024 * 1024 + 1];
        assert_eq!(distinct_lines(b"a", &oversized, b"a"), None);
    }
}
