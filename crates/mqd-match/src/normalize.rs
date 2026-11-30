// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Tag normalization for artist/title matching across different pressings & remasters.

/// Normalize an artist or track title string:
/// - full Unicode lowercasing (M13: handles Cyrillic, Greek, Turkish, etc.)
/// - folds Latin diacritics and ligatures (`ß` -> `ss`, `æ` -> `ae`, `œ` -> `oe`, `ł` -> `l`, etc.)
/// - strips parenthetical/bracketed edition/remaster tags using whole-word/phrase matching
///   so real titles like `(Atmosphere)` are preserved while `(Dolby Atmos)` / `(2011 Remaster)` are stripped
/// - removes trailing `- Remastered ...` suffixes and collapses punctuation/whitespace.
pub fn normalize_tag_text(raw: &str) -> String {
    let lower = raw.to_lowercase();
    let folded = fold_diacritics_and_ligatures(&lower);

    // Remove parenthetical/bracketed remaster/edition noise
    let no_parens = strip_edition_brackets(&folded);

    // Strip trailing "- remaster..." or "- mono mix" / "- stereo mix" suffixes
    let cut = if let Some((head, tail)) = no_parens.rsplit_once(" - ") {
        if is_edition_noise(tail) {
            head
        } else {
            &no_parens
        }
    } else {
        &no_parens
    };

    let mut out = String::with_capacity(cut.len());
    let mut prev_space = true;
    for ch in cut.chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

fn strip_edition_brackets(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '(' || c == '[' {
            let close = if c == '(' { ')' } else { ']' };
            let mut inner = String::new();
            let mut closed = false;
            for nc in chars.by_ref() {
                if nc == close {
                    closed = true;
                    break;
                }
                inner.push(nc);
            }
            if !closed || !is_edition_noise(&inner) {
                out.push(' ');
                out.push_str(&inner);
                out.push(' ');
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// M13: Match edition/remaster noise strictly on whole word or whole phrase boundaries
/// so substrings inside unrelated words (e.g. "atmos" in "(Atmosphere)") are NOT stripped.
fn is_edition_noise(s: &str) -> bool {
    let tokens: Vec<String> = tokenize_alnum(s);
    if tokens.is_empty() {
        return false;
    }

    const SINGLE_WORDS: &[&str] = &[
        "remaster",
        "remastered",
        "deluxe",
        "expanded",
        "anniversary",
        "edition",
        "mqa",
        "hires",
        "24bit",
        "hdcd",
        "sacd",
        "atmos",
        "spatial",
    ];
    if tokens
        .iter()
        .any(|tok| SINGLE_WORDS.contains(&tok.as_str()))
    {
        return true;
    }

    const PHRASES: &[&[&str]] = &[
        &["hi", "res"],
        &["24", "bit"],
        &["stereo", "mix"],
        &["mono", "mix"],
        &["bonus", "track"],
        &["album", "version"],
    ];
    for phrase in PHRASES {
        if tokens.len() >= phrase.len()
            && tokens
                .windows(phrase.len())
                .any(|w| w.iter().zip(*phrase).all(|(a, b)| a == b))
        {
            return true;
        }
    }

    false
}

fn tokenize_alnum(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            cur.push(ch);
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn fold_diacritics_and_ligatures(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'ā' | 'ă' | 'ą' => out.push('a'),
            'é' | 'è' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => out.push('e'),
            'í' | 'ì' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => out.push('i'),
            'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'ō' | 'ŏ' | 'ő' => out.push('o'),
            'ú' | 'ù' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => out.push('u'),
            'ñ' | 'ń' | 'ņ' | 'ň' => out.push('n'),
            'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => out.push('c'),
            'ý' | 'ÿ' | 'ŷ' => out.push('y'),
            'ł' | 'ļ' | 'ĺ' | 'ŀ' => out.push('l'),
            'ś' | 'ŝ' | 'ş' | 'š' => out.push('s'),
            'ź' | 'ż' | 'ž' => out.push('z'),
            'ŕ' | 'ŗ' | 'ř' => out.push('r'),
            'ď' | 'đ' => out.push('d'),
            'ţ' | 'ť' | 'ŧ' => out.push('t'),
            'ğ' | 'ĝ' | 'ġ' | 'ģ' => out.push('g'),
            'ß' => out.push_str("ss"),
            'æ' => out.push_str("ae"),
            'œ' => out.push_str("oe"),
            _ => out.push(c),
        }
    }
    out
}

/// Extract normalized `(mbid, isrc, norm_artist, norm_title, norm_album)` from raw Vorbis tags.
pub fn extract_identity_tags(
    tags: &[(String, String)],
    fallback_rel_path: &str,
) -> (Option<String>, Option<String>, String, String, String) {
    let first = |keys: &[&str]| -> Option<String> {
        for k in keys {
            if let Some((_, v)) = tags.iter().find(|(tk, _)| tk.eq_ignore_ascii_case(k)) {
                let t = v.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
        None
    };

    let mbid = first(&["MUSICBRAINZ_RECORDINGID", "MUSICBRAINZ_TRACKID", "UFID"])
        .map(|s| s.to_ascii_lowercase());
    let isrc = first(&["ISRC"]).map(|s| {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_uppercase()
    });
    let artist = first(&["ARTIST", "ALBUMARTIST"]).unwrap_or_default();
    let title = first(&["TITLE"]).unwrap_or_else(|| {
        std::path::Path::new(fallback_rel_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(fallback_rel_path)
            .to_string()
    });
    let album = first(&["ALBUM"]).unwrap_or_else(|| {
        std::path::Path::new(fallback_rel_path)
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    });

    (
        mbid,
        isrc,
        normalize_tag_text(&artist),
        normalize_tag_text(&title),
        normalize_tag_text(&album),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_remaster_suffixes_and_diacritics() {
        assert_eq!(
            normalize_tag_text("Étoile (2011 Remastered Version)"),
            "etoile"
        );
        assert_eq!(normalize_tag_text("Time - 2023 Remaster"), "time");
        assert_eq!(normalize_tag_text("Pink Floyd [MQA Studio]"), "pink floyd");
    }

    #[test]
    fn preserves_non_noise_parentheticals_like_atmosphere_m13() {
        assert_eq!(
            normalize_tag_text("Interlude (Atmosphere)"),
            "interlude atmosphere"
        );
        assert_eq!(
            normalize_tag_text("Interlude (Dolby Atmos Mix)"),
            "interlude"
        );
        assert_eq!(normalize_tag_text("Song (24-Bit Hi-Res)"), "song");
    }

    #[test]
    fn folds_unicode_case_and_extended_latin_ligatures_m13() {
        assert_eq!(normalize_tag_text("Łódź Straße Cœur Æther"), "lodz strasse coeur aether");
        assert_eq!(normalize_tag_text("Чайковский"), "чайковский");
        assert_eq!(normalize_tag_text("Dvořák"), "dvorak");
    }
}
