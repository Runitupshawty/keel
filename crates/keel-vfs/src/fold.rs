//! Accent folding shared by folder sync, disk usage name filters, extraction and bulk rename.
//! `is_combining`, `LATIN1`, `LATIN_EXT_A` and `strip_accent` are copied from keel-query's text.rs.

pub(crate) fn is_combining(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36f}' | '\u{1ab0}'..='\u{1aff}' | '\u{1dc0}'..='\u{1dff}' | '\u{20d0}'..='\u{20ff}' | '\u{fe20}'..='\u{fe2f}')
}

/// Base letters of U+00C0..U+017F (`.` = no plain base letter, kept as is).
pub(crate) const LATIN1: &[u8; 64] =
    b"AAAAAA.CEEEEIIIIDNOOOOO.OUUUUY..aaaaaa.ceeeeiiiidnooooo.ouuuuy.y";
pub(crate) const LATIN_EXT_A: &[u8; 128] = b"AaAaAaCcCcCcCcDdDdEeEeEeEeEeGgGgGgGgHhHhIiIiIiIiIi..JjKk.LlLlLlLlLlNnNnNn...OoOoOo..RrRrRrSsSsSsSsTtTtTtUuUuUuUuUuUuWwYyYZzZzZz.";

pub(crate) fn strip_accent(c: char) -> char {
    let cp = c as u32;
    let base = match cp {
        0xc0..=0xff => LATIN1[(cp - 0xc0) as usize],
        0x100..=0x17f => LATIN_EXT_A[(cp - 0x100) as usize],
        _ => b'.',
    };
    if base == b'.' {
        c
    } else {
        base as char
    }
}

/// The key two extracted names share when they are one file on the destination disk:
/// case- and accent-blind on macOS and Windows (README / readme, NFC / NFD), exact elsewhere.
/// shortcut: also folds names that differ only by accent (resume / résumé), which then keep
/// both with a rename; use real Unicode normalisation if that ever matters.
pub fn fold_key(name: &str) -> String {
    if cfg!(any(windows, target_os = "macos")) {
        name.chars()
            .filter(|c| !is_combining(*c))
            .map(strip_accent)
            .flat_map(char::to_lowercase)
            .collect()
    } else {
        name.to_owned()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn fold_key_matches_nfc_and_nfd_on_folding_disks() {
        let (nfc, nfd) = (
            super::fold_key("Caf\u{e9}.txt"),
            super::fold_key("cafe\u{301}.TXT"),
        );
        if cfg!(any(windows, target_os = "macos")) {
            assert_eq!(nfc, nfd);
            assert_eq!(nfc, "cafe.txt");
        } else {
            assert_ne!(nfc, nfd);
        }
    }
}
