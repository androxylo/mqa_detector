// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Tag normalization for artist/title matching across different pressings & remasters.

/// Normalize an artist or track title string:
/// - lowercases ASCII
/// - strips parenthetical/bracketed edition/remaster tags (e.g. `(2011 Remaster)`, `[MQA]`, `(Deluxe)`)
/// - removes trailing `- Remastered ...` suffixes
/// - folds common accented Latin characters and collapses punctuation/whitespace.
pub fn normalize_tag_text(raw: &str) -> String {
    let folded = fold_basic_diacritics(raw);
    let lower = folded.to_ascii_lowercase();

    // Remove parenthetical/bracketed remaster/edition noise
    let no_parens = strip_edition_brackets(&lower);

    // Strip trailing "- remaster..." or "- mono" / "- stereo" suffixes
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
            for nc in chars.by_ref() {
                if nc == close {
                    break;
                }
                inner.push(nc);
            }
            if !is_edition_noise(&inner) {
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

fn is_edition_noise(s: &str) -> bool {
    let t = s.trim();
    const KEYWORDS: &[&str] = &[
        "remaster",
        "remastered",
        "deluxe",
        "expanded",
        "anniversary",
        "edition",
        "mqa",
        "hi-res",
        "hires",
        "24bit",
        "24-bit",
        "hdcd",
        "sacd",
        "atmos",
        "spatial",
        "stereo mix",
        "mono mix",
        "bonus track",
        "album version",
    ];
    KEYWORDS.iter().any(|kw| t.contains(kw))
}

fn fold_basic_diacritics(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let mapped = match c {
            'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'Á' | 'À' | 'Â' | 'Ä' | 'Ã' | 'Å' => 'a',
            'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' | 'Í' | 'Ì' | 'Î' | 'Ï' => 'i',
            'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'Ó' | 'Ò' | 'Ô' | 'Ö' | 'Õ' | 'Ø' => 'o',
            'ú' | 'ù' | 'û' | 'ü' | 'Ú' | 'Ù' | 'Û' | 'Ü' => 'u',
            'ñ' | 'Ñ' => 'n',
            'ç' | 'Ç' => 'c',
            'ý' | 'ÿ' | 'Ý' => 'y',
            _ => c,
        };
        out.push(mapped);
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
        assert_eq!(
            normalize_tag_text("Time - 2023 Remaster"),
            "time"
        );
        assert_eq!(
            normalize_tag_text("Pink Floyd [MQA Studio]"),
            "pink floyd"
        );
    }
}
