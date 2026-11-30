//! Bounded host advances for one immutable planning pass, shared across candidate slices.
use std::collections::BTreeMap;

use crate::InlineTextStyle;
use wasmppt_deck::Emu;

const MAX_ENTRIES: usize = 4_096;
const MAX_KEY_BYTES: usize = 256 * 1_024;

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Style {
    size: u32,
    family: Option<String>,
    bold: bool,
    italic: bool,
}

impl From<InlineTextStyle<'_>> for Style {
    fn from(value: InlineTextStyle<'_>) -> Self {
        Self {
            size: value.font_size,
            family: value.typeface.map(str::to_owned),
            bold: value.bold,
            italic: value.italic,
        }
    }
}

#[derive(Default)]
pub(crate) struct InlineAdvanceCache {
    styles: BTreeMap<Style, BTreeMap<String, Emu>>,
    entries: usize,
    key_bytes: usize,
}

impl InlineAdvanceCache {
    pub(crate) fn get(&self, text: &str, style: InlineTextStyle<'_>) -> Option<Emu> {
        self.styles.get(&Style::from(style))?.get(text).copied()
    }

    pub(crate) fn insert(&mut self, text: &str, style: InlineTextStyle<'_>, width: Emu) {
        let bytes = text
            .len()
            .saturating_add(style.typeface.map_or(0, str::len));
        if self.entries >= MAX_ENTRIES || bytes > MAX_KEY_BYTES.saturating_sub(self.key_bytes) {
            return;
        }
        let widths = self.styles.entry(Style::from(style)).or_default();
        if !widths.contains_key(text) {
            widths.insert(text.to_owned(), width);
            self.entries += 1;
            self.key_bytes += bytes;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_font_style_and_text_are_part_of_the_key() {
        let style = InlineTextStyle {
            font_size: 2000,
            typeface: Some("Arial"),
            bold: false,
            italic: false,
        };
        let mut cache = InlineAdvanceCache::default();
        cache.insert("Purpose", style, 100);
        assert_eq!(cache.get("Purpose", style), Some(100));
        assert_eq!(cache.get("purpose", style), None);
        for other in [
            InlineTextStyle {
                font_size: 2100,
                ..style
            },
            InlineTextStyle {
                typeface: Some("Aptos"),
                ..style
            },
            InlineTextStyle {
                typeface: None,
                ..style
            },
            InlineTextStyle {
                bold: true,
                ..style
            },
            InlineTextStyle {
                italic: true,
                ..style
            },
        ] {
            assert_eq!(cache.get("Purpose", other), None);
        }
        assert_eq!(InlineAdvanceCache::default().get("Purpose", style), None);
    }

    #[test]
    fn entry_and_owned_text_limits_skip_caching_without_evicting_existing_values() {
        let style = InlineTextStyle {
            font_size: 2000,
            typeface: None,
            bold: false,
            italic: false,
        };
        let mut cache = InlineAdvanceCache::default();
        for index in 0..MAX_ENTRIES + 1 {
            cache.insert(&index.to_string(), style, index as i64);
        }
        assert_eq!(cache.entries, MAX_ENTRIES);
        assert_eq!(cache.get("0", style), Some(0));
        assert_eq!(cache.get(&MAX_ENTRIES.to_string(), style), None);
        let mut cache = InlineAdvanceCache::default();
        cache.insert(&"x".repeat(MAX_KEY_BYTES + 1), style, 1);
        assert_eq!(cache.entries, 0);
        cache.insert("x", style, 1);
        cache.insert("x", style, 2);
        assert_eq!(cache.entries, 1);
        assert_eq!(cache.get("x", style), Some(1));
    }
}
