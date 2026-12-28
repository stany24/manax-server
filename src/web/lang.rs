//! The language of a web page: the one the user chose, else picked from `Accept-Language` among English and the catalogues of `locales/` (turned
//! into [`CATALOGUES`] by `build.rs`), English when none fits. English is the text of the templates, so it has no
//! catalogue and a text a catalogue lacks is shown in English. Dates and numbers are written as the language does.

use chrono::{DateTime, Datelike, Utc};

/// How a language picks the form of a plural from a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluralRule {
    /// One form.
    Never,
    /// The first form for 1, the second for all else (English, German...).
    NotOne,
    /// The first form for 0 and 1, the second for all else (French).
    MoreThanOne,
}

impl PluralRule {
    fn form(self, n: u64) -> usize {
        match self {
            Self::Never => 0,
            Self::NotOne => usize::from(n != 1),
            Self::MoreThanOne => usize::from(n > 1),
        }
    }
}

/// The texts of one language: the English text, then its forms, sorted by English text.
pub struct Catalogue {
    pub code: &'static str,
    pub plural: PluralRule,
    pub entries: &'static [(&'static str, &'static [&'static str])],
}

include!(concat!(env!("OUT_DIR"), "/catalogues.rs"));

/// The language of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lang(Option<&'static Catalogue>);

impl PartialEq for Catalogue {
    fn eq(&self, other: &Self) -> bool {
        self.code == other.code
    }
}

impl Eq for Catalogue {}

impl std::fmt::Debug for Catalogue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code)
    }
}

impl Lang {
    pub const ENGLISH: Self = Self(None);

    /// The language of an `Accept-Language` header: the first the client prefers that is supported, whatever its
    /// region (`fr-CH` is French); English when there is none, or the header is missing.
    pub fn negotiate(header: Option<&str>) -> Self {
        let mut wanted: Vec<(&str, u32)> = header
            .unwrap_or_default()
            .split(',')
            .filter_map(|item| {
                let mut parts = item.split(';');
                let tag = parts.next()?.trim();
                let weight = match parts.find_map(|parameter| parameter.trim().strip_prefix("q=")) {
                    Some(q) => (q.trim().parse::<f32>().ok()? * 1000.0) as u32,
                    None => 1000,
                };
                (!tag.is_empty() && weight > 0).then_some((tag, weight))
            })
            .collect();
        // Stable: of equal weights the first stays first.
        wanted.sort_by_key(|(_, weight)| std::cmp::Reverse(*weight));
        for (tag, _) in wanted {
            let language = tag.split('-').next().unwrap_or_default();
            if language.eq_ignore_ascii_case("en") {
                return Self::ENGLISH;
            }
            if let Some(catalogue) = CATALOGUES.iter().find(|c| c.code.eq_ignore_ascii_case(language)) {
                return Self(Some(catalogue));
            }
        }
        Self::ENGLISH
    }

    /// Every language there is, English first.
    pub fn all() -> impl Iterator<Item = Self> {
        std::iter::once(Self::ENGLISH).chain(CATALOGUES.iter().map(|catalogue| Self(Some(catalogue))))
    }

    /// The language of a code, `None` when there is no catalogue of it.
    pub fn of_code(code: &str) -> Option<Self> {
        Self::all().find(|lang| lang.code() == code)
    }

    /// The code for `<html lang>`.
    pub fn code(self) -> &'static str {
        self.0.map_or("en", |catalogue| catalogue.code)
    }

    /// The text in this language, itself when it has no translation.
    pub fn t(self, text: &'static str) -> &'static str {
        self.forms(text)
            .and_then(|(_, forms)| forms.first().copied())
            .unwrap_or(text)
    }

    /// The form of a plural for `n`: `singular` and `plural` are the English texts, the key of the entry is
    /// `singular`.
    pub fn plural(self, singular: &'static str, plural: &'static str, n: u64) -> &'static str {
        match self.forms(singular) {
            Some((rule, forms)) => forms.get(rule.form(n)).or(forms.first()).copied().unwrap_or(singular),
            None if n == 1 => singular,
            None => plural,
        }
    }

    fn forms(self, text: &str) -> Option<(PluralRule, &'static [&'static str])> {
        let catalogue = self.0?;
        let index = catalogue.entries.binary_search_by(|(id, _)| (*id).cmp(text)).ok()?;
        Some((catalogue.plural, catalogue.entries[index].1))
    }

    /// A whole number with the language's thousands separator.
    pub fn number(self, n: i64) -> String {
        let separator = match self.code() {
            "fr" => '\u{202f}',
            "de" | "es" | "id" | "it" | "pt" => '.',
            _ => ',',
        };
        let digits = n.unsigned_abs().to_string();
        let mut grouped = String::new();
        for (index, digit) in digits.chars().enumerate() {
            if index > 0 && (digits.len() - index).is_multiple_of(3) {
                grouped.push(separator);
            }
            grouped.push(digit);
        }
        if n < 0 { format!("-{grouped}") } else { grouped }
    }

    /// What a chapter is called: its number after the translated `prefix`, or the title of a special one.
    pub fn chapter(self, prefix: &str, number: Option<u32>, title: Option<&str>) -> String {
        match (number, title) {
            (Some(number), _) => format!("{prefix} {number}"),
            (None, title) => title.unwrap_or_default().to_owned(),
        }
    }

    /// A date: year first in English, day first in the other languages.
    pub fn date(self, date: DateTime<Utc>) -> String {
        let (year, month, day) = (date.year(), date.month(), date.day());
        match self.code() {
            "de" => format!("{day:02}.{month:02}.{year}"),
            "es" | "fr" | "id" | "it" | "pt" => format!("{day:02}/{month:02}/{year}"),
            _ => format!("{year}-{month:02}-{day:02}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn of(code: &str) -> Lang {
        Lang::of_code(code).unwrap()
    }

    #[test]
    fn the_language_comes_from_the_header_by_weight() {
        assert_eq!(Lang::negotiate(Some("fr-CH, fr;q=0.9, en;q=0.8")).code(), "fr");
        assert_eq!(Lang::negotiate(Some("nl, en;q=0.5, fr;q=0.8")).code(), "fr");
        assert_eq!(Lang::negotiate(Some("pt-BR, en;q=0.5")).code(), "pt");
        assert_eq!(Lang::negotiate(Some("en-GB,fr;q=0.5")).code(), "en");
        assert_eq!(Lang::negotiate(Some("FR")).code(), "fr");
    }

    #[test]
    fn english_is_the_language_when_none_fits() {
        for header in [
            None,
            Some(""),
            Some("nl, ja;q=0.5"),
            Some("*"),
            Some("fr;q=0"),
            Some("fr;q=x"),
        ] {
            assert_eq!(Lang::negotiate(header), Lang::ENGLISH, "{header:?}");
        }
    }

    #[test]
    fn a_language_is_found_by_its_code() {
        assert_eq!(Lang::of_code("en"), Some(Lang::ENGLISH));
        for code in ["de", "es", "fr", "id", "it", "pt"] {
            assert_eq!(of(code).code(), code);
        }
        assert_eq!(Lang::of_code("nl"), None);
        assert_eq!(Lang::of_code(""), None);
    }

    #[test]
    fn a_text_is_translated_or_stays_english() {
        assert_eq!(of("fr").t("Sign in"), "Se connecter");
        assert_eq!(of("fr").t("A text nobody translated"), "A text nobody translated");
        assert_eq!(Lang::ENGLISH.t("Sign in"), "Sign in");
    }

    #[test]
    fn plural_forms_follow_the_rule_of_the_language() {
        assert_eq!(PluralRule::NotOne.form(0), 1);
        assert_eq!(PluralRule::NotOne.form(1), 0);
        assert_eq!(PluralRule::NotOne.form(2), 1);
        assert_eq!(PluralRule::MoreThanOne.form(0), 0);
        assert_eq!(PluralRule::MoreThanOne.form(1), 0);
        assert_eq!(PluralRule::MoreThanOne.form(2), 1);
        assert_eq!(PluralRule::Never.form(7), 0);
        assert_eq!(Lang::ENGLISH.plural("chapter", "chapters", 1), "chapter");
        assert_eq!(Lang::ENGLISH.plural("chapter", "chapters", 0), "chapters");
    }

    #[test]
    fn numbers_and_dates_are_written_as_the_language_does() {
        assert_eq!(Lang::ENGLISH.number(1234567), "1,234,567");
        assert_eq!(Lang::ENGLISH.number(-12), "-12");
        assert_eq!(of("fr").number(1234), "1\u{202f}234");
        assert_eq!(of("fr").number(999), "999");
        assert_eq!(of("de").number(1234567), "1.234.567");
        let date = Utc.with_ymd_and_hms(2026, 12, 5, 8, 0, 0).unwrap();
        assert_eq!(Lang::ENGLISH.date(date), "2026-12-05");
        assert_eq!(of("fr").date(date), "05/12/2026");
        assert_eq!(of("es").date(date), "05/12/2026");
        assert_eq!(of("de").date(date), "05.12.2026");
        assert_eq!(of("id").date(date), "05/12/2026");
    }
}
