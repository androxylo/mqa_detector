// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Tag normalization for artist/title matching across different pressings & remasters.

use unicode_normalization::UnicodeNormalization;

/// Version/performance words that denote a distinct recording identity and must NEVER be dropped
/// when stripping edition/remaster brackets or `feat.` clauses (M24).
const IDENTITY_PRESERVING_WORDS: &[&str] = &[
    "live",
    "remix",
    "remixed",
    "edit",
    "edited",
    "radio",
    "single",
    "extended",
    "club",
    "dub",
    "demo",
    "acoustic",
    "unplugged",
    "instrumental",
    "karaoke",
    "acapella",
    "cappella",
    "orchestral",
    "reprise",
    "outtake",
    "alternate",
    "alt",
    "take",
    "session",
    "sessions",
    "rework",
    "reworked",
    "bootleg",
    "mashup",
    "medley",
];

/// Single-word anchors indicating mastering/packaging edition noise (at least one anchor word or
/// anchor phrase must appear inside a bracket/suffix for it to be treated as edition noise).
const EDITION_ANCHOR_WORDS: &[&str] = &[
    "remaster",
    "remastered",
    "remastering",
    "deluxe",
    "expanded",
    "anniversary",
    "edition",
    "mqa",
    "hires",
    "24bit",
    "16bit",
    "hdcd",
    "sacd",
    "dsd",
    "atmos",
    "spatial",
    "reissue",
    "reissued",
    "mfsl",
    "mofi",
    "xrcd",
    "k2hd",
    "uhqr",
    "bluspec",
];

/// Multi-word anchor phrases indicating edition/format noise.
const EDITION_ANCHOR_PHRASES: &[&[&str]] = &[
    &["hi", "res"],
    &["24", "bit"],
    &["16", "bit"],
    &["stereo", "mix"],
    &["mono", "mix"],
    &["dolby", "atmos"],
    &["bonus", "track"],
    &["album", "version"],
    &["mqa", "studio"],
    &["master", "quality"],
    &["blu", "spec"],
    &["shm", "cd"],
    &["shm", "sacd"],
    &["digital", "master"],
    &["original", "master"],
];

/// Filler/modifier words allowed to accompany an edition anchor inside a pure-noise bracket (M24).
/// Any token NOT covered by `EDITION_ANCHOR_WORDS`, `EDITION_FILLER_WORDS`, or year/ordinal/rate
/// prevents the bracket from being stripped.
const EDITION_FILLER_WORDS: &[&str] = &[
    "version",
    "ver",
    "mix",
    "master",
    "mastered",
    "mastering",
    "studio",
    "dolby",
    "audio",
    "sound",
    "super",
    "special",
    "limited",
    "collector",
    "collectors",
    "standard",
    "original",
    "official",
    "digital",
    "analog",
    "vinyl",
    "cd",
    "lp",
    "shm",
    "japanese",
    "japan",
    "uk",
    "us",
    "eu",
    "international",
    "mono",
    "stereo",
    "hi",
    "res",
    "high",
    "resolution",
    "lossless",
    "flac",
    "pcm",
    "quality",
    "authenticated",
    "bonus",
    "track",
    "tracks",
    "album",
    "disc",
    "disk",
    "blu",
    "spec",
    "bit",
    "bits",
    "khz",
    "hz",
    "the",
    "of",
    "and",
    "in",
    "by",
];

/// Normalize a track title or general tag string (M13 + M23 + M24):
/// - Unicode NFKC normalization (composes NFD Latin accents and Japanese dakuten/handakuten so
///   `カ\u{3099}` becomes `ガ` and never collides with `カ`; folds fullwidth/halfwidth forms)
/// - full Unicode lowercasing and Latin diacritic/ligature folding (`ß` -> `ss`, `æ` -> `ae`, etc.)
/// - removes apostrophes without splitting words (`Don't` -> `dont`, `O'Connor` -> `oconnor`)
/// - strips `feat.` / `ft.` / `featuring` guest credits (unless paired with live/remix identity)
/// - strips parenthetical/bracketed edition/remaster tags ONLY when every token inside is pure
///   edition noise (never stripping `live`, `remix`, `edit`, `demo`, `acoustic`, `instrumental`)
/// - removes trailing `- Remastered ...` suffixes and collapses punctuation/whitespace.
pub fn normalize_tag_text(raw: &str) -> String {
    let nfkc_lower: String = raw.nfkc().collect::<String>().to_lowercase();
    let folded = fold_diacritics_ligatures_and_apostrophes(&nfkc_lower);

    // Strip unbracketed `feat.` / `ft.` / `featuring` clauses outside brackets before bracket handling.
    let no_unbracketed_feat = strip_unbracketed_feat(&folded);

    // Remove pure-edition and guest-credit parenthetical/bracketed groups.
    let no_parens = strip_edition_brackets(&no_unbracketed_feat);

    // Strip trailing "- remaster..." or "- mono mix" / "- stereo mix" suffixes when strictly noise.
    let mut cut = no_parens.as_str();
    while let Some((head, tail)) = cut.rsplit_once(" - ") {
        if is_edition_noise(tail) {
            cut = head;
        } else {
            break;
        }
    }

    collapse_alnum_spaces(cut)
}

/// Normalize an artist string, additionally handling `"The Artist"` / `"Artist, The"` (M23).
pub fn normalize_artist_text(raw: &str) -> String {
    let nfkc_lower: String = raw.nfkc().collect::<String>().to_lowercase();
    // Handle inverted sort form `"Beatles, The"` before punctuation collapse.
    let trimmed = nfkc_lower.trim();
    let without_trailing_the = trimmed
        .strip_suffix(", the")
        .filter(|head| !head.trim().is_empty())
        .unwrap_or(trimmed);

    let base = normalize_tag_text(without_trailing_the);
    let mut tokens = base.split_whitespace();
    if let (Some("the"), Some(_second)) = (tokens.next(), tokens.next()) {
        base.strip_prefix("the ").unwrap_or(&base).to_string()
    } else {
        base
    }
}

fn collapse_alnum_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.chars() {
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

/// Strip unbracketed `feat.` / `ft.` / `featuring` segments (up to the next `(`, `[`, ` - `, or
/// end of string) when preceded by a non-numeric word and not containing identity-preserving words.
fn strip_unbracketed_feat(s: &str) -> String {
    // Split on bracket/dash boundaries while preserving delimiters so `(Radio Edit)` after `feat.` survives.
    let mut out = String::with_capacity(s.len());
    let mut depth_paren = 0usize;
    let mut depth_brack = 0usize;
    let mut seg_start = 0usize;

    let flush_plain_segment = |seg: &str, dst: &mut String| {
        if let Some(cut_idx) = find_feat_cut_offset(seg) {
            let dash_pos = seg[cut_idx..].find(" - ").map(|off| cut_idx + off);
            let feat_slice = match dash_pos {
                Some(dp) => &seg[cut_idx..dp],
                None => &seg[cut_idx..],
            };
            let feat_tokens = tokenize_alnum(feat_slice);
            let preserves_identity = feat_tokens
                .iter()
                .any(|t| IDENTITY_PRESERVING_WORDS.contains(&t.as_str()));
            if !preserves_identity {
                dst.push_str(&seg[..cut_idx]);
                if let Some(dp) = dash_pos {
                    dst.push_str(&seg[dp..]);
                }
                return;
            }
        }
        dst.push_str(seg);
    };

    for (idx, ch) in s.char_indices() {
        if ch == '(' {
            if depth_paren == 0 && depth_brack == 0 {
                flush_plain_segment(&s[seg_start..idx], &mut out);
                seg_start = idx;
            }
            depth_paren += 1;
        } else if ch == '[' {
            if depth_paren == 0 && depth_brack == 0 {
                flush_plain_segment(&s[seg_start..idx], &mut out);
                seg_start = idx;
            }
            depth_brack += 1;
        } else if ch == ')' && depth_paren > 0 {
            depth_paren -= 1;
            if depth_paren == 0 && depth_brack == 0 {
                out.push_str(&s[seg_start..idx + ch.len_utf8()]);
                seg_start = idx + ch.len_utf8();
            }
        } else if ch == ']' && depth_brack > 0 {
            depth_brack -= 1;
            if depth_paren == 0 && depth_brack == 0 {
                out.push_str(&s[seg_start..idx + ch.len_utf8()]);
                seg_start = idx + ch.len_utf8();
            }
        }
    }
    if seg_start < s.len() {
        if depth_paren == 0 && depth_brack == 0 {
            flush_plain_segment(&s[seg_start..], &mut out);
        } else {
            out.push_str(&s[seg_start..]);
        }
    }
    out
}

/// Find the byte offset of a standalone `feat` / `ft` / `featuring` token within a plain (non-bracketed)
/// segment, stopping before any `" - "` separator and requiring a non-numeric preceding word.
fn find_feat_cut_offset(seg: &str) -> Option<usize> {
    let search_part = seg.split(" - ").next().unwrap_or(seg);
    let mut prev_word: Option<&str> = None;
    let mut word_start: Option<usize> = None;

    for (idx, ch) in search_part.char_indices() {
        if ch.is_alphanumeric() {
            if word_start.is_none() {
                word_start = Some(idx);
            }
        } else if let Some(ws) = word_start.take() {
            let word = &search_part[ws..idx];
            if is_feat_marker_with_context(word, prev_word) {
                return Some(ws);
            }
            prev_word = Some(word);
        }
    }
    if let Some(ws) = word_start {
        let word = &search_part[ws..];
        if is_feat_marker_with_context(word, prev_word) {
            return Some(ws);
        }
    }
    None
}

fn is_feat_marker_with_context(word: &str, prev_word: Option<&str>) -> bool {
    if !matches!(word, "feat" | "ft" | "featuring") {
        return false;
    }
    let Some(prev) = prev_word else {
        return false;
    };
    // Avoid misinterpreting measurements like "10 ft. Tall" as "featuring".
    !prev.chars().all(|c| c.is_ascii_digit())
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
            if !closed || (!is_edition_noise(&inner) && !is_feat_bracket(&inner)) {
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

/// Returns true when a bracketed group is solely a guest credit like `(feat. Pharrell Williams)`
/// and does not contain recording-identity words like `live`, `remix`, `edit`, etc.
fn is_feat_bracket(s: &str) -> bool {
    let tokens = tokenize_alnum(s);
    if tokens.len() < 2 {
        return false;
    }
    if !matches!(tokens[0].as_str(), "feat" | "ft" | "featuring") {
        return false;
    }
    !tokens
        .iter()
        .any(|tok| IDENTITY_PRESERVING_WORDS.contains(&tok.as_str()))
}

fn is_edition_numeric_token(tok: &str) -> bool {
    // Four-digit year (e.g. 1999, 2011, 2024)
    if tok.len() == 4 && tok.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(year) = tok.parse::<u16>() {
            if (1900..=2099).contains(&year) {
                return true;
            }
        }
    }
    // Anniversary ordinals (e.g. 10th, 25th, 50th, 1st, 2nd, 3rd)
    for suffix in ["st", "nd", "rd", "th"] {
        if let Some(num) = tok.strip_suffix(suffix) {
            if !num.is_empty() && num.len() <= 3 && num.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }
    // Common PCM bit-depth / sample-rate numbers & glued forms (e.g. 24, 16, 96, 192, 96khz, 441khz)
    if matches!(
        tok,
        "16" | "24"
            | "32"
            | "44"
            | "441"
            | "48"
            | "88"
            | "882"
            | "96"
            | "176"
            | "1764"
            | "192"
            | "352"
            | "384"
    ) {
        return true;
    }
    if let Some(num) = tok.strip_suffix("khz").or_else(|| tok.strip_suffix("hz")) {
        if !num.is_empty() && num.len() <= 6 && num.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    false
}

/// M13 + M24: Match edition/remaster noise strictly on whole-word/phrase boundaries AND require
/// EVERY token inside the bracket/suffix to be noise. Never drops identity-preserving words like
/// `live`, `remix`, `edit`, `demo`, `acoustic`, or `instrumental`.
fn is_edition_noise(s: &str) -> bool {
    let tokens: Vec<String> = tokenize_alnum(s);
    if tokens.is_empty() {
        return false;
    }

    // M24 hard guard: never strip brackets containing performance/version identity words.
    if tokens
        .iter()
        .any(|tok| IDENTITY_PRESERVING_WORDS.contains(&tok.as_str()))
    {
        return false;
    }

    let has_anchor_word = tokens
        .iter()
        .any(|tok| EDITION_ANCHOR_WORDS.contains(&tok.as_str()));
    let has_anchor_phrase = EDITION_ANCHOR_PHRASES.iter().any(|phrase| {
        tokens.len() >= phrase.len()
            && tokens
                .windows(phrase.len())
                .any(|w| w.iter().zip(*phrase).all(|(a, b)| a == b))
    });
    if !has_anchor_word && !has_anchor_phrase {
        return false;
    }

    // M24: Every single token must be an edition anchor, allowed filler, or year/ordinal/rate.
    tokens.iter().all(|tok| {
        let t = tok.as_str();
        EDITION_ANCHOR_WORDS.contains(&t)
            || EDITION_FILLER_WORDS.contains(&t)
            || is_edition_numeric_token(t)
    })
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

fn is_combining_diacritic(c: char) -> bool {
    matches!(
        c as u32,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE20..=0xFE2F
    )
}

fn fold_diacritics_ligatures_and_apostrophes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        // M23: Apostrophes and residual combining diacritics must not split words.
        if matches!(c, '\'' | '\u{2019}' | '\u{2018}' | '\u{02BC}') || is_combining_diacritic(c) {
            continue;
        }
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
            'ď' | 'đ' | 'ð' => out.push('d'),
            'ţ' | 'ť' | 'ŧ' => out.push('t'),
            'ğ' | 'ĝ' | 'ġ' | 'ģ' => out.push('g'),
            'ß' => out.push_str("ss"),
            'æ' => out.push_str("ae"),
            'œ' => out.push_str("oe"),
            'þ' => out.push_str("th"),
            _ => out.push(c),
        }
    }
    out
}

/// Extract normalized `(mbid, isrc, norm_artist, norm_title, norm_album)` from raw Vorbis tags.
fn is_canonical_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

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

    // Only accept canonical 36-character UUIDs from dedicated MusicBrainz tags (never arbitrary UFID).
    let mbid = first(&["MUSICBRAINZ_RECORDINGID", "MUSICBRAINZ_TRACKID"])
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| is_canonical_uuid(s));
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
        normalize_artist_text(&artist),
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
        assert_eq!(
            normalize_tag_text("Łódź Straße Cœur Æther"),
            "lodz strasse coeur aether"
        );
        assert_eq!(normalize_tag_text("Чайковский"), "чайковский");
        assert_eq!(normalize_tag_text("Dvořák"), "dvorak");
    }

    #[test]
    fn m23_nfkc_japanese_dakuten_fullwidth_apostrophes_the_and_feat() {
        // NFD Latin combining diaeresis must not split "Mötley" into "mo tley".
        assert_eq!(
            normalize_tag_text("Mo\u{0308}tley Cru\u{0308}e"),
            "motley crue"
        );

        // NFD Japanese dakuten/handakuten compose via NFKC so ガ never collides with カ.
        let nfd_ga = "カ\u{3099}";
        let nfc_ga = "ガ";
        let ka = "カ";
        assert_eq!(normalize_tag_text(nfd_ga), normalize_tag_text(nfc_ga));
        assert_ne!(normalize_tag_text(nfd_ga), normalize_tag_text(ka));

        // Fullwidth ASCII & fullwidth parens/spaces fold cleanly.
        assert_eq!(
            normalize_tag_text("Ｐｉｎｋ　Ｆｌｏｙｄ（２０１１　Ｒｅｍａｓｔｅｒ）"),
            "pink floyd"
        );

        // Apostrophes do not split words.
        assert_eq!(
            normalize_tag_text("Don't Stop Believin’"),
            "dont stop believin"
        );
        assert_eq!(normalize_artist_text("Sinéad O’Connor"), "sinead oconnor");

        // Leading/trailing "The" on artists.
        assert_eq!(normalize_artist_text("The Beatles"), "beatles");
        assert_eq!(normalize_artist_text("Beatles, The"), "beatles");
        assert_eq!(normalize_artist_text("The"), "the");

        // Guest credit ("feat." / "ft." / "featuring") symmetry between artist & title.
        assert_eq!(
            normalize_artist_text("Daft Punk feat. Pharrell Williams"),
            "daft punk"
        );
        assert_eq!(
            normalize_tag_text("Get Lucky (feat. Pharrell Williams)"),
            "get lucky"
        );
        assert_eq!(
            normalize_tag_text("Get Lucky ft. Pharrell Williams (Radio Edit)"),
            "get lucky radio edit"
        );
        assert_eq!(
            normalize_tag_text("Get Lucky feat. Pharrell - Radio Edit"),
            "get lucky radio edit"
        );
        assert_eq!(normalize_tag_text("Feat of Strength"), "feat of strength");
    }

    #[test]
    fn m24_edition_stripping_preserves_live_remix_edit_demo_acoustic_instrumental() {
        assert_eq!(
            normalize_tag_text("Song (Live 1975, 2011 Remaster)"),
            "song live 1975 2011 remaster"
        );
        assert_eq!(
            normalize_tag_text("Song (Club Remix - Deluxe Edition)"),
            "song club remix"
        );
        assert_eq!(
            normalize_tag_text("Song (Club Remix, Deluxe Edition)"),
            "song club remix deluxe edition"
        );
        assert_ne!(
            normalize_tag_text("Song (Club Remix - Deluxe Edition)"),
            normalize_tag_text("Song")
        );
        assert_eq!(
            normalize_tag_text("Song (Radio Edit, 2020 Remaster)"),
            "song radio edit 2020 remaster"
        );
        assert_eq!(
            normalize_tag_text("Song (Acoustic Demo) [24-Bit/96kHz Remaster]"),
            "song acoustic demo"
        );
        assert_eq!(
            normalize_tag_text("Song (Instrumental) (25th Anniversary Edition)"),
            "song instrumental"
        );
        // Distinct versions MUST NOT collide with studio title "song".
        assert_ne!(
            normalize_tag_text("Song (Live 1975, 2011 Remaster)"),
            normalize_tag_text("Song (2011 Remaster)")
        );
    }

    #[test]
    fn mbid_rejects_ufid_and_non_uuid_strings() {
        let valid_uuid = "123e4567-e89b-12d3-a456-426614174000";
        let (mbid_ufid, _, _, _, _) =
            extract_identity_tags(&[("UFID".into(), valid_uuid.into())], "track.flac");
        assert_eq!(mbid_ufid, None, "UFID must not be accepted as MBID");

        let (mbid_bad, _, _, _, _) = extract_identity_tags(
            &[("MUSICBRAINZ_RECORDINGID".into(), "not-a-uuid".into())],
            "track.flac",
        );
        assert_eq!(mbid_bad, None);

        let (mbid_ok, _, _, _, _) = extract_identity_tags(
            &[(
                "MUSICBRAINZ_RECORDINGID".into(),
                valid_uuid.to_ascii_uppercase(),
            )],
            "track.flac",
        );
        assert_eq!(mbid_ok.as_deref(), Some(valid_uuid));
    }
}
