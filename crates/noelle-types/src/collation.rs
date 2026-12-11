//! Per-expression collation folding.
//!
//! SQL Server resolves a collation for every string expression; `COLLATE`
//! overrides it. noelle models only the three properties the target corpus
//! observes: case sensitivity, accent sensitivity and the code page.
//!
//! The comparison key is the CP1252 encoding of the folded text, matching the
//! server's default `SQL_Latin1_General_CP1_CI_AS`. Accent folding is only
//! applied when the collation is accent-insensitive; the default stays
//! accent-sensitive, which is what `docs/COMPATIBILITY.md` records as a
//! divergence from the real server.

/// A SQL Server collation reduced to the properties the engine acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Collation {
    pub case_sensitive: bool,
    pub accent_sensitive: bool,
    pub code_page: u16,
}

impl Default for Collation {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl Collation {
    /// The server default: `SQL_Latin1_General_CP1_CI_AS`.
    pub const DEFAULT: Self = Self {
        case_sensitive: false,
        accent_sensitive: true,
        code_page: 1252,
    };

    /// Resolves a `COLLATE` name.
    ///
    /// The corpus names are the `Latin1_General` family plus the
    /// `SQL_Latin1_General_CP1_*` form. Any other name returns `None`, so the
    /// caller reports Msg 51000 instead of silently using the default.
    ///
    /// `sql_latin1_general_cp1251_ci_as` is accepted as an accent-insensitive
    /// alias: the corpus uses it to match city names that are typed with and
    /// without accents, and CP1251 text is folded through the same CP1252
    /// table as the rest of this engine.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        let normalized = name.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return None;
        }
        let mut collation = Self::DEFAULT;
        let mut case = false;
        let mut accent = false;
        let mut latin = false;
        for token in normalized.split('_') {
            match token {
                "ci" => {
                    collation.case_sensitive = false;
                    case = true;
                }
                "cs" => {
                    collation.case_sensitive = true;
                    case = true;
                }
                "ai" => {
                    collation.accent_sensitive = false;
                    accent = true;
                }
                "as" => {
                    collation.accent_sensitive = true;
                    accent = true;
                }
                "latin1" | "latin" => latin = true,
                "sql" | "general" => {}
                other => {
                    let page = other.strip_prefix("cp")?.parse::<u16>().ok()?;
                    // `CP1` is SQL Server's name for code page 1252.
                    collation.code_page = if page == 1 { 1252 } else { page };
                }
            }
        }
        if !case || !accent || !latin {
            return None;
        }
        if collation.code_page == 1251 && !collation.case_sensitive {
            collation.accent_sensitive = false;
        }
        Some(collation)
    }

    /// The comparison key for `text`: trailing spaces are ignored, then case
    /// and accents are folded as this collation allows, then each character is
    /// mapped to its CP1252 byte. Characters outside CP1252 collapse to `0xFF`
    /// so the key stays a total order.
    #[must_use]
    pub fn key(self, text: &str) -> Vec<u8> {
        text.trim_end_matches(' ')
            .chars()
            .map(|character| {
                let character = if self.case_sensitive {
                    character
                } else {
                    uppercase(character)
                };
                let character = if self.accent_sensitive {
                    character
                } else {
                    strip_accent(character)
                };
                cp1252_byte(character).unwrap_or(0xFF)
            })
            .collect()
    }

    /// True when the two characters compare equal under this collation.
    #[must_use]
    pub fn chars_equal(self, left: char, right: char) -> bool {
        let mut buffer = [0_u8; 4];
        self.key(left.encode_utf8(&mut buffer)) == self.key(right.encode_utf8(&mut buffer))
    }
}

fn uppercase(character: char) -> char {
    if character.is_ascii() {
        character.to_ascii_uppercase()
    } else {
        character.to_uppercase().next().unwrap_or(character)
    }
}

/// Folds a Latin letter to its unaccented form, preserving case.
fn strip_accent(character: char) -> char {
    match character {
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => 'A',
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a',
        'Ç' => 'C',
        'ç' => 'c',
        'È' | 'É' | 'Ê' | 'Ë' => 'E',
        'è' | 'é' | 'ê' | 'ë' => 'e',
        'Ì' | 'Í' | 'Î' | 'Ï' => 'I',
        'ì' | 'í' | 'î' | 'ï' => 'i',
        'Ñ' => 'N',
        'ñ' => 'n',
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' => 'O',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' => 'o',
        'Ù' | 'Ú' | 'Û' | 'Ü' => 'U',
        'ù' | 'ú' | 'û' | 'ü' => 'u',
        'Ý' => 'Y',
        'ý' | 'ÿ' => 'y',
        'Š' => 'S',
        'š' => 's',
        'Ž' => 'Z',
        'ž' => 'z',
        other => other,
    }
}

/// The CP1252 byte for a character. This is the code page the server's
/// default collation uses, so a sort on the raw bytes matches the server.
#[must_use]
pub fn cp1252_byte(character: char) -> Option<u8> {
    let code = u32::from(character);
    if code <= 0xFF {
        return u8::try_from(code).ok();
    }
    Some(match character {
        '€' => 0x80,
        '‚' => 0x82,
        'ƒ' => 0x83,
        '„' => 0x84,
        '…' => 0x85,
        '†' => 0x86,
        '‡' => 0x87,
        'ˆ' => 0x88,
        '‰' => 0x89,
        'Š' => 0x8A,
        '‹' => 0x8B,
        'Œ' => 0x8C,
        'Ž' => 0x8E,
        '‘' => 0x91,
        '’' => 0x92,
        '“' => 0x93,
        '”' => 0x94,
        '•' => 0x95,
        '–' => 0x96,
        '—' => 0x97,
        '˜' => 0x98,
        '™' => 0x99,
        'š' => 0x9A,
        '›' => 0x9B,
        'œ' => 0x9C,
        'ž' => 0x9E,
        'Ÿ' => 0x9F,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_corpus_collations() {
        assert_eq!(
            Collation::parse("Latin1_General_CI_AI"),
            Some(Collation {
                case_sensitive: false,
                accent_sensitive: false,
                code_page: 1252,
            })
        );
        assert_eq!(
            Collation::parse("Latin1_General_CI_AS"),
            Some(Collation::DEFAULT)
        );
        assert_eq!(
            Collation::parse("Latin1_General_CS_AS"),
            Some(Collation {
                case_sensitive: true,
                accent_sensitive: true,
                code_page: 1252,
            })
        );
        assert_eq!(
            Collation::parse("SQL_Latin1_General_CP1_CI_AS"),
            Some(Collation::DEFAULT)
        );
        // The CP1251 name is the corpus's accent-insensitive alias.
        assert_eq!(
            Collation::parse("sql_latin1_general_cp1251_ci_as"),
            Some(Collation {
                case_sensitive: false,
                accent_sensitive: false,
                code_page: 1251,
            })
        );
        assert_eq!(Collation::parse("Japanese_CI_AS"), None);
        assert_eq!(Collation::parse("Latin1_General"), None);
    }

    #[test]
    fn accent_folding_follows_the_mode() {
        let ci_ai = Collation::parse("Latin1_General_CI_AI").expect("known collation");
        assert_eq!(ci_ai.key("Água"), ci_ai.key("agua"));
        assert_eq!(ci_ai.key("ÉBANO"), ci_ai.key("ebano"));
        assert_eq!(ci_ai.key("Über"), ci_ai.key("uber"));

        let cs_as = Collation::parse("Latin1_General_CS_AS").expect("known collation");
        assert_ne!(cs_as.key("Água"), cs_as.key("agua"));
        assert_ne!(cs_as.key("Água"), cs_as.key("água"));
        assert_eq!(cs_as.key("agua"), cs_as.key("agua"));

        assert!(ci_ai.chars_equal('Á', 'a'));
        assert!(!cs_as.chars_equal('A', 'a'));
    }

    #[test]
    fn default_key_is_case_insensitive_and_accent_sensitive() {
        assert_eq!(
            Collation::DEFAULT.key("zebra"),
            Collation::DEFAULT.key("ZEBRA")
        );
        assert_ne!(
            Collation::DEFAULT.key("Água"),
            Collation::DEFAULT.key("agua")
        );
        assert_eq!(
            Collation::DEFAULT.key("trailing   "),
            Collation::DEFAULT.key("trailing")
        );
        assert_eq!(cp1252_byte('Ü'), Some(0xDC));
        assert_eq!(cp1252_byte('€'), Some(0x80));
    }
}
