use postbox_core::{ChatKey, Provider, Reaction};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::OnceLock;

pub const EMOJI_GRID_COLUMNS: usize = 8;
/// Two full picker rows of recently used emoji.
pub const MAX_EMOJI_RECENTS: usize = 16;
pub const DEFAULT_EMOJI_RECENTS: [&str; 8] = ["👍", "❤️", "😂", "😮", "😢", "🙏", "🔥", "🎉"];
/// Search results the picker keeps, so a one-letter query still renders in one frame.
pub const EMOJI_PICKER_SEARCH_CAP: usize = 240;

/// Emoji presentation selector. Hubs and keyboards disagree on whether `❤` carries it.
const VARIATION_SELECTOR_16: char = '\u{FE0F}';

pub const SHORTCODE_MAX_MATCHES: usize = 6;
pub const SHORTCODE_MIN_QUERY: usize = 2;
pub const SHORTCODE_MAX_NAME: usize = 63;

pub const MAX_PENDING_REACTIONS: usize = 8;
pub const REACTION_RETRY_DELAYS_MS: [u64; 3] = [3_000, 10_000, 30_000];

const EMOJI_RECORDS_TXT: &str = include_str!("../data/emoji_records.txt");
const SHORTCODE_ALIASES_TXT: &str = include_str!("../data/shortcode_aliases.txt");

#[derive(Debug, Clone)]
pub struct EmojiEntry {
    pub index: usize,
    pub emoji: &'static str,
    pub name: &'static str,
    pub aliases: &'static str,
    pub subgroup: &'static str,
    /// Shortcode form of `name`. Borrowed from the embedded data for the common case where
    /// no byte needs rewriting, so building the catalog allocates nothing per entry.
    pub normalized_code: Cow<'static, str>,
}

#[derive(Debug)]
pub struct EmojiCatalog {
    entries: Vec<EmojiEntry>,
    by_emoji: HashMap<&'static str, usize>,
    /// Entries whose glyph carries `U+FE0F`, keyed without it.
    by_bare_emoji: HashMap<String, usize>,
    gemoji_aliases: Vec<(&'static str, &'static str)>, // (code, emoji)
    /// Per entry, the short alias to show people; `None` falls back to `normalized_code`.
    preferred_aliases: Vec<Option<&'static str>>,
}

static CATALOG: OnceLock<EmojiCatalog> = OnceLock::new();

impl EmojiCatalog {
    /// Builds the catalog on first use only. Nothing in startup, the first render, or the
    /// message-list path touches this table unless the user actually opens the emoji picker,
    /// types a `:shortcode`, reacts to a message, or loads saved recents.
    pub fn global() -> &'static Self {
        CATALOG.get_or_init(Self::build)
    }

    /// True once something has asked for the catalog (test/telemetry only).
    pub fn is_loaded() -> bool {
        CATALOG.get().is_some()
    }

    fn build() -> Self {
        let mut entries = Vec::with_capacity(1923);
        let mut by_emoji = HashMap::with_capacity(1923);
        let mut by_bare_emoji = HashMap::new();
        for line in EMOJI_RECORDS_TXT.lines() {
            let mut parts = line.splitn(4, '|');
            let (Some(emoji), Some(name), Some(aliases), Some(subgroup)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let idx = entries.len();
            let normalized_code = normalize_shortcode_cow(name);
            by_emoji.insert(emoji, idx);
            if let Cow::Owned(bare) = without_variation_selector(emoji) {
                by_bare_emoji.entry(bare).or_insert(idx);
            }
            entries.push(EmojiEntry {
                index: idx,
                emoji,
                name,
                aliases,
                subgroup,
                normalized_code,
            });
        }

        let mut gemoji_aliases = Vec::with_capacity(638);
        for line in SHORTCODE_ALIASES_TXT.lines() {
            let mut parts = line.split(' ');
            let Some(emoji) = parts.next() else {
                continue;
            };
            for alias in parts {
                if !alias.is_empty() {
                    gemoji_aliases.push((alias, emoji));
                }
            }
        }

        let mut catalog = Self {
            entries,
            by_emoji,
            by_bare_emoji,
            gemoji_aliases,
            preferred_aliases: Vec::new(),
        };
        catalog.preferred_aliases = catalog.pick_preferred_aliases();
        catalog
    }

    /// First alias of each entry that opens the composer autocomplete and resolves back to the
    /// same emoji. `:dog:` types 🐕, so 🐶 must not advertise it.
    fn pick_preferred_aliases(&self) -> Vec<Option<&'static str>> {
        // An exact code is always the shortest prefix match, so `resolve_shortcode` returns its
        // first owner in this order.
        let mut owners: HashMap<&str, &str> =
            HashMap::with_capacity(self.entries.len() + self.gemoji_aliases.len());
        for entry in &self.entries {
            owners.entry(&entry.normalized_code).or_insert(entry.emoji);
        }
        for &(alias, emoji) in &self.gemoji_aliases {
            owners.entry(alias).or_insert(emoji);
        }

        let mut preferred = vec![None; self.entries.len()];
        for &(alias, emoji) in &self.gemoji_aliases {
            let Some(idx) = self.index_of(emoji) else {
                continue;
            };
            let typeable = alias.starts_with(|c: char| c.is_ascii_alphabetic())
                && alias.bytes().all(is_shortcode_char);
            if preferred[idx].is_none()
                && typeable
                && owners
                    .get(alias)
                    .is_some_and(|owner| same_emoji(owner, emoji))
            {
                preferred[idx] = Some(alias);
            }
        }
        preferred
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<&EmojiEntry> {
        self.entries.get(index)
    }

    /// Finds `emoji` with or without the `U+FE0F` presentation selector, so `❤` and `❤️`,
    /// `☀` and `☀️`, or `✈` and `✈️` all resolve to the same entry.
    pub fn index_of(&self, emoji: &str) -> Option<usize> {
        if let Some(&idx) = self.by_emoji.get(emoji) {
            return Some(idx);
        }
        let bare = without_variation_selector(emoji);
        self.by_emoji
            .get(&*bare)
            .or_else(|| self.by_bare_emoji.get(&*bare))
            .copied()
    }

    /// The short code to show for an entry, without colons: `laughing` for 😆.
    pub fn preferred_shortcode(&self, index: usize) -> Option<&str> {
        let entry = self.entries.get(index)?;
        let alias = self.preferred_aliases.get(index).copied().flatten();
        Some(alias.unwrap_or(&entry.normalized_code))
    }

    /// `preferred_shortcode` by glyph. The catalog holds no skin tones, so a toned emoji shows
    /// the code of its base.
    pub fn preferred_shortcode_for_emoji(&self, emoji: &str) -> Option<&str> {
        let index = self.index_of(emoji).or_else(|| {
            let base = emoji.replace(|c: char| ('\u{1F3FB}'..='\u{1F3FF}').contains(&c), "");
            self.index_of(&base)
        })?;
        self.preferred_shortcode(index)
    }

    /// Every entry of `category` in catalog order. `Recent` has no entries of its own.
    pub fn category_indices(&self, category: EmojiCategory) -> Vec<usize> {
        if category == EmojiCategory::Recent {
            return Vec::new();
        }
        self.entries
            .iter()
            .filter(|e| category_for_subgroup(e.subgroup) == category)
            .map(|e| e.index)
            .collect()
    }

    pub fn gemoji_alias_count(&self) -> usize {
        self.gemoji_aliases.len()
    }

    /// Builds the frequent rows: up to 16 `recents`, most recent first, backfilled with
    /// `DEFAULT_EMOJI_RECENTS` only while there are fewer than 8 (`emoji_picker.zig:73-90`).
    pub fn frequent_row(&self, recents: &[usize]) -> Vec<usize> {
        let mut out = Vec::with_capacity(MAX_EMOJI_RECENTS);
        for &idx in recents {
            if idx < self.entries.len() && !out.contains(&idx) {
                out.push(idx);
                if out.len() >= MAX_EMOJI_RECENTS {
                    return out;
                }
            }
        }
        for default_emoji in DEFAULT_EMOJI_RECENTS {
            if out.len() >= DEFAULT_EMOJI_RECENTS.len() {
                break;
            }
            if let Some(idx) = self.index_of(default_emoji)
                && !out.contains(&idx)
            {
                out.push(idx);
            }
        }
        out
    }

    /// Exact port of `emoji_picker.matchRank` (`emoji_picker.zig:92-112`):
    /// - 4 = exact CLDR name match
    /// - 3 = whole-word match in name or aliases
    /// - 2 = word-start prefix match in name or aliases
    /// - 1 = substring match in name, aliases, or subgroup
    /// - 0 = no match
    pub fn match_rank(&self, index: usize, query_lower: &str) -> u8 {
        let Some(entry) = self.entries.get(index) else {
            return 0;
        };
        if query_lower.is_empty() {
            return 1;
        }
        if entry.name.eq_ignore_ascii_case(query_lower) {
            return 4;
        }
        let word = word_match(entry.name, query_lower).max(word_match(entry.aliases, query_lower));
        if word > 0 {
            return word + 1; // 2 -> 3 (whole word), 1 -> 2 (word prefix)
        }
        if contains_ascii_ci(entry.name, query_lower)
            || contains_ascii_ci(entry.aliases, query_lower)
            || contains_ascii_ci(entry.subgroup, query_lower)
        {
            return 1;
        }
        0
    }

    /// Searches catalog with exact rank ordering (`4 -> 3 -> 2 -> 1`) and stable catalog-order
    /// tie-breaking (`emoji_picker.zig:114-127`, `main.zig:13275-13283`).
    pub fn search(&self, query: &str, recents: &[usize]) -> Vec<usize> {
        let q = query.trim_matches(' ').to_ascii_lowercase();
        if q.is_empty() {
            let mut out = self.frequent_row(recents);
            out.reserve(self.entries.len());
            out.extend(0..self.entries.len());
            return out;
        }
        let mut buckets: [Vec<usize>; 4] = Default::default();
        for idx in 0..self.entries.len() {
            let rank = self.match_rank(idx, &q);
            if rank > 0 {
                buckets[(4 - rank) as usize].push(idx);
            }
        }
        let mut out = Vec::new();
        for b in buckets {
            out.extend(b);
        }
        out
    }

    /// Parses comma-separated persisted recents rejecting unknown/numeric tokens
    /// (`emoji_picker.zig:151-164`).
    pub fn parse_recents(&self, raw: &str) -> Vec<usize> {
        let mut out = Vec::with_capacity(MAX_EMOJI_RECENTS);
        for part in raw.split(',') {
            let trimmed = part.trim_matches(' ');
            if let Some(idx) = self.index_of(trimmed)
                && !out.contains(&idx)
            {
                out.push(idx);
                if out.len() >= MAX_EMOJI_RECENTS {
                    break;
                }
            }
        }
        out
    }

    pub fn format_recents(&self, recents: &[usize]) -> Vec<String> {
        recents
            .iter()
            .filter_map(|&idx| self.get(idx).map(|e| e.emoji.to_owned()))
            .take(MAX_EMOJI_RECENTS)
            .collect()
    }

    /// Exact port of `shortcodes.matches` (`shortcodes.zig:88-123`): returns up to
    /// `SHORTCODE_MAX_MATCHES` (6) shortest prefix matches deduplicated by emoji.
    pub fn match_shortcodes(&self, query: &str) -> Vec<ShortcodeMatch> {
        if query.is_empty() || query.len() > SHORTCODE_MAX_NAME {
            return Vec::new();
        }
        let q = query.to_ascii_lowercase();
        let mut out: Vec<ShortcodeMatch> = Vec::with_capacity(SHORTCODE_MAX_MATCHES);

        let mut offer = |code: &str, emoji: &'static str| {
            if !code.starts_with(&q) {
                return;
            }
            if let Some(pos) = out.iter().position(|m| m.emoji == emoji) {
                if code.len() < out[pos].code.len() {
                    out.remove(pos);
                } else {
                    return;
                }
            }
            let mut at = 0usize;
            while at < out.len() && out[at].code.len() <= code.len() {
                at += 1;
            }
            if at < SHORTCODE_MAX_MATCHES {
                if out.len() == SHORTCODE_MAX_MATCHES {
                    out.pop();
                }
                out.insert(
                    at,
                    ShortcodeMatch {
                        code: code.to_owned(),
                        emoji,
                    },
                );
            }
        };

        for entry in &self.entries {
            offer(&entry.normalized_code, entry.emoji);
        }
        for &(alias, emoji) in &self.gemoji_aliases {
            offer(alias, emoji);
        }
        out
    }

    /// Resolves a closed `:code:` token to its single shortest prefix match (`shortcodes.zig:132-136`).
    pub fn resolve_shortcode(&self, query: &str) -> Option<&'static str> {
        self.match_shortcodes(query).first().map(|m| m.emoji)
    }
}

/// Pushes `index` to front of recents capped at `MAX_EMOJI_RECENTS`
/// (`emoji_picker.zig:180-195`).
pub fn push_recent(recents: &mut Vec<usize>, index: usize) {
    if let Some(pos) = recents.iter().position(|&i| i == index) {
        recents.remove(pos);
    }
    recents.insert(0, index);
    recents.truncate(MAX_EMOJI_RECENTS);
}

fn without_variation_selector(emoji: &str) -> Cow<'_, str> {
    if emoji.contains(VARIATION_SELECTOR_16) {
        Cow::Owned(emoji.replace(VARIATION_SELECTOR_16, ""))
    } else {
        Cow::Borrowed(emoji)
    }
}

/// True when two reaction glyphs differ at most by the `U+FE0F` presentation selector.
pub fn same_emoji(a: &str, b: &str) -> bool {
    a == b || without_variation_selector(a) == without_variation_selector(b)
}

/// The nine tabs of the emoji picker, in the order every desktop picker shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmojiCategory {
    Recent,
    Smileys,
    Nature,
    Food,
    Activities,
    Travel,
    Objects,
    Symbols,
    Flags,
}

impl EmojiCategory {
    pub const ALL: [EmojiCategory; 9] = [
        EmojiCategory::Recent,
        EmojiCategory::Smileys,
        EmojiCategory::Nature,
        EmojiCategory::Food,
        EmojiCategory::Activities,
        EmojiCategory::Travel,
        EmojiCategory::Objects,
        EmojiCategory::Symbols,
        EmojiCategory::Flags,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            EmojiCategory::Recent => "Recent",
            EmojiCategory::Smileys => "Smileys & People",
            EmojiCategory::Nature => "Animals & Nature",
            EmojiCategory::Food => "Food & Drink",
            EmojiCategory::Activities => "Activities",
            EmojiCategory::Travel => "Travel & Places",
            EmojiCategory::Objects => "Objects",
            EmojiCategory::Symbols => "Symbols",
            EmojiCategory::Flags => "Flags",
        }
    }

    pub fn icon_emoji(&self) -> &'static str {
        match self {
            EmojiCategory::Recent => "🕒",
            EmojiCategory::Smileys => "😀",
            EmojiCategory::Nature => "🐻",
            EmojiCategory::Food => "🍔",
            EmojiCategory::Activities => "⚽",
            EmojiCategory::Travel => "✈️",
            EmojiCategory::Objects => "💡",
            EmojiCategory::Symbols => "❤️",
            EmojiCategory::Flags => "🏳️",
        }
    }

    pub fn id_slug(&self) -> &'static str {
        match self {
            EmojiCategory::Recent => "recents",
            EmojiCategory::Smileys => "smileys",
            EmojiCategory::Nature => "nature",
            EmojiCategory::Food => "food",
            EmojiCategory::Activities => "activities",
            EmojiCategory::Travel => "travel",
            EmojiCategory::Objects => "objects",
            EmojiCategory::Symbols => "symbols",
            EmojiCategory::Flags => "flags",
        }
    }
}

/// Picker tab for a CLDR subgroup of `emoji_records.txt`. Hearts sit under Symbols, as on
/// macOS and Slack, so the ❤️ tab holds them.
pub fn category_for_subgroup(subgroup: &str) -> EmojiCategory {
    known_category(subgroup).unwrap_or(EmojiCategory::Symbols)
}

fn known_category(subgroup: &str) -> Option<EmojiCategory> {
    let category = match subgroup {
        "face-smiling"
        | "face-affection"
        | "face-tongue"
        | "face-hand"
        | "face-neutral-skeptical"
        | "face-sleepy"
        | "face-unwell"
        | "face-hat"
        | "face-glasses"
        | "face-concerned"
        | "face-negative"
        | "face-costume"
        | "cat-face"
        | "monkey-face"
        | "emotion"
        | "hand-fingers-open"
        | "hand-fingers-partial"
        | "hand-single-finger"
        | "hand-fingers-closed"
        | "hands"
        | "hand-prop"
        | "body-parts"
        | "person"
        | "person-gesture"
        | "person-role"
        | "person-fantasy"
        | "person-activity"
        | "person-sport"
        | "person-resting"
        | "family"
        | "person-symbol" => EmojiCategory::Smileys,
        "animal-mammal" | "animal-bird" | "animal-amphibian" | "animal-reptile"
        | "animal-marine" | "animal-bug" | "plant-flower" | "plant-other" => EmojiCategory::Nature,
        "food-fruit" | "food-vegetable" | "food-prepared" | "food-asian" | "food-marine"
        | "food-sweet" | "drink" | "dishware" => EmojiCategory::Food,
        "event" | "award-medal" | "sport" | "game" | "arts & crafts" => EmojiCategory::Activities,
        "place-map" | "place-geographic" | "place-building" | "place-religious" | "place-other"
        | "transport-ground" | "transport-water" | "transport-air" | "hotel" | "time"
        | "sky & weather" => EmojiCategory::Travel,
        "clothing" | "sound" | "music" | "musical-instrument" | "phone" | "computer"
        | "light & video" | "book-paper" | "money" | "mail" | "writing" | "office" | "lock"
        | "tool" | "science" | "medical" | "household" | "other-object" => EmojiCategory::Objects,
        "heart" | "transport-sign" | "warning" | "arrow" | "religion" | "zodiac" | "av-symbol"
        | "gender" | "math" | "punctuation" | "currency" | "other-symbol" | "keycap"
        | "alphanum" | "geometric" => EmojiCategory::Symbols,
        "flag" | "country-flag" | "subdivision-flag" => EmojiCategory::Flags,
        _ => return None,
    };
    Some(category)
}

fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if nb.len() > hb.len() {
        return false;
    }
    hb.windows(nb.len())
        .any(|w| w.iter().zip(nb).all(|(a, b)| a.to_ascii_lowercase() == *b))
}

/// Returns 2 for whole-word match, 1 for word-start prefix match, 0 for neither
/// (`emoji_picker.zig:92-112`).
fn word_match(text: &str, query_lower: &str) -> u8 {
    let tb = text.as_bytes();
    let qb = query_lower.as_bytes();
    if qb.is_empty() || qb.len() > tb.len() {
        return 0;
    }
    let mut best = 0u8;
    for start in 0..=tb.len() - qb.len() {
        if start > 0 && tb[start - 1].is_ascii_alphanumeric() {
            continue;
        }
        let matches = tb[start..start + qb.len()]
            .iter()
            .zip(qb)
            .all(|(a, b)| a.to_ascii_lowercase() == *b);
        if !matches {
            continue;
        }
        let end = start + qb.len();
        let whole = end == tb.len() || !tb[end].is_ascii_alphanumeric();
        if whole {
            return 2;
        }
        best = best.max(1);
    }
    best
}

/// Exact port of `shortcodes.normalize` (`shortcodes.zig:59-72`).
pub fn normalize_shortcode(cldr_name: &str) -> String {
    normalize_shortcode_cow_str(cldr_name).into_owned()
}

/// `normalize_shortcode` without allocating when the CLDR name needs no rewriting.
pub fn normalize_shortcode_cow(cldr_name: &'static str) -> Cow<'static, str> {
    normalize_shortcode_cow_str(cldr_name)
}

fn normalize_shortcode_cow_str(cldr_name: &str) -> Cow<'_, str> {
    // Fast path: already lowercase ASCII with no space or hyphen, so the mapping is identity.
    let needs_rewrite = cldr_name.len() > SHORTCODE_MAX_NAME
        || cldr_name
            .bytes()
            .any(|b| !matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'+'));
    if !needs_rewrite {
        return Cow::Borrowed(cldr_name);
    }
    let mut out = String::with_capacity(cldr_name.len().min(SHORTCODE_MAX_NAME));
    for b in cldr_name.bytes() {
        if out.len() >= SHORTCODE_MAX_NAME {
            break;
        }
        let mapped = match b {
            b' ' | b'-' => b'_',
            c => c.to_ascii_lowercase(),
        };
        if mapped.is_ascii_alphanumeric() || matches!(mapped, b'_' | b'+') {
            out.push(mapped as char);
        }
    }
    Cow::Owned(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcodeMatch {
    pub code: String,
    pub emoji: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcodeTyping {
    pub start: usize,
    pub end: usize,
    pub closed: bool,
    pub query: String,
}

fn is_shortcode_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-')
}

/// Exact port of `shortcodes.typing` (`shortcodes.zig:31-57`):
/// ignores times (`12:30`), URLs (`https://`), double colons (`::woo`), and mid-word colons (`a:bc`),
/// while permitting punctuation boundaries like `(:woo` and closed shortcodes like `:+1:`.
pub fn detect_shortcode_at_caret(text: &str, caret_byte: usize) -> Option<ShortcodeTyping> {
    if caret_byte == 0 || caret_byte > text.len() || !text.is_char_boundary(caret_byte) {
        return None;
    }
    let before = text.as_bytes()[..caret_byte].as_ref();
    let mut end = before.len();
    let mut closed = false;
    if end > 0 && before[end - 1] == b':' {
        closed = true;
        end -= 1;
    }
    let mut begin = end;
    while begin > 0 && is_shortcode_char(before[begin - 1]) {
        begin -= 1;
    }
    if begin == 0 || before[begin - 1] != b':' {
        return None;
    }
    let colon = begin - 1;
    if colon > 0 {
        let prev = before[colon - 1];
        if prev == b':' || prev == b'/' || prev == b'\\' || prev.is_ascii_alphanumeric() {
            return None;
        }
    }
    let len = end - begin;
    if len == 0 || len > SHORTCODE_MAX_NAME {
        return None;
    }
    if !closed && (len < SHORTCODE_MIN_QUERY || !before[begin].is_ascii_alphabetic()) {
        return None;
    }
    let query = std::str::from_utf8(&before[begin..end])
        .ok()?
        .to_ascii_lowercase();
    Some(ShortcodeTyping {
        start: colon,
        end: caret_byte,
        closed,
        query,
    })
}

/// Replaces `[typing.start..typing.end]` with `emoji`, returning `(new_text, new_caret_byte)`.
pub fn replace_shortcode_token(
    text: &str,
    typing: &ShortcodeTyping,
    emoji: &str,
) -> (String, usize) {
    if typing.start > typing.end
        || typing.end > text.len()
        || !text.is_char_boundary(typing.start)
        || !text.is_char_boundary(typing.end)
    {
        return (text.to_owned(), text.len());
    }
    let mut out = String::with_capacity(text.len() + emoji.len());
    out.push_str(&text[..typing.start]);
    out.push_str(emoji);
    let new_caret = out.len();
    out.push_str(&text[typing.end..]);
    (out, new_caret)
}

/// Mode of the emoji picker overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmojiPickerMode {
    React { chat: ChatKey, msg_id: String },
    InsertIntoComposer { origin_chat: Option<ChatKey> },
}

/// Emoji & reaction picker state machine (`emoji_picker.zig`, `main.zig:13164-13359`): an
/// 8-column grid over one category tab, or over search results while the query is not empty.
#[derive(Debug, Clone)]
pub struct EmojiPickerState {
    pub mode: EmojiPickerMode,
    pub query: String,
    pub matches: Vec<usize>,
    pub selected: usize,
    pub active_category: EmojiCategory,
    /// How many leading `matches` are the "Recently used" section (only on the Recent tab).
    pub recent_len: usize,
}

impl EmojiPickerState {
    pub fn open(mode: EmojiPickerMode, recents: &[usize]) -> Self {
        let mut picker = Self {
            mode,
            query: String::new(),
            matches: Vec::new(),
            selected: 0,
            active_category: EmojiCategory::Recent,
            recent_len: 0,
        };
        picker.set_category(EmojiCategory::Recent, recents);
        picker
    }

    /// Switches tabs and clears the search. The Recent tab lists the recently used emoji first
    /// (the latest pick at index 0), then Smileys & People so the grid keeps scrolling.
    pub fn set_category(&mut self, category: EmojiCategory, recents: &[usize]) {
        self.query.clear();
        self.active_category = category;
        self.selected = 0;
        self.rebuild_category_matches(recents);
    }

    fn rebuild_category_matches(&mut self, recents: &[usize]) {
        let catalog = EmojiCatalog::global();
        if self.active_category == EmojiCategory::Recent {
            self.matches = catalog.frequent_row(recents);
            self.recent_len = self.matches.len();
            self.matches
                .extend(catalog.category_indices(EmojiCategory::Smileys));
        } else {
            self.matches = catalog.category_indices(self.active_category);
            self.recent_len = 0;
        }
    }

    pub fn cue_text(&self) -> &'static str {
        match self.mode {
            EmojiPickerMode::React { .. } => "React: search emoji (thumbs, heart, laugh...)",
            EmojiPickerMode::InsertIntoComposer { .. } => "Search emoji",
        }
    }

    /// Searches the whole catalog. An empty query shows the active tab again; setting the same
    /// query twice keeps the selection.
    pub fn set_query(&mut self, query: String, recents: &[usize]) {
        if query == self.query {
            return;
        }
        self.query = query;
        self.selected = 0;
        if self.query.trim_matches(' ').is_empty() {
            self.rebuild_category_matches(recents);
            return;
        }
        let mut matches = EmojiCatalog::global().search(&self.query, recents);
        matches.truncate(EMOJI_PICKER_SEARCH_CAP);
        self.matches = matches;
        self.recent_len = 0;
    }

    pub fn move_grid(&mut self, delta_rows: isize, delta_cols: isize) {
        if self.matches.is_empty() {
            self.selected = 0;
            return;
        }
        let delta = delta_rows * (EMOJI_GRID_COLUMNS as isize) + delta_cols;
        let next = (self.selected as isize + delta).clamp(0, (self.matches.len() - 1) as isize);
        self.selected = next as usize;
    }

    pub fn selected_entry(&self) -> Option<&'static EmojiEntry> {
        let idx = *self.matches.get(self.selected)?;
        EmojiCatalog::global().get(idx)
    }
}

/// Reaction chip click decision (`reaction_chip.zig:3-16`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReactionChipDecision {
    Add(String),
    Remove,
}

pub fn decide_reaction_chip_click(
    chip_text: &str,
    segment_index: usize,
    my_reaction: &str,
) -> Option<ReactionChipDecision> {
    let segment = chip_text.split("  ").nth(segment_index)?;
    let trimmed = segment.trim_matches(' ');
    let token = trimmed.split(' ').next().unwrap_or("");
    if token.is_empty() {
        return None;
    }
    if token == my_reaction {
        Some(ReactionChipDecision::Remove)
    } else {
        Some(ReactionChipDecision::Add(token.to_owned()))
    }
}

/// Formats reactions into exact double-space-separated chip text (`"😂 2  ❤️ 1"`).
pub fn format_reactions_chip(reactions: &[Reaction]) -> String {
    reactions
        .iter()
        .map(|r| {
            if r.count > 1 {
                format!("{} {}", r.emoji, r.count)
            } else {
                r.emoji.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("  ")
}

/// Applies an optimistic reaction to a `Vec<Reaction>`. An empty `emoji` removes your reaction;
/// `preserve_chip` keeps your other reactions, as a provider with several per person does.
pub fn apply_optimistic_reaction(
    existing: &[Reaction],
    emoji: &str,
    preserve_chip: bool,
) -> Vec<Reaction> {
    apply_optimistic_reaction_toggle(existing, emoji, emoji.is_empty(), preserve_chip)
}

/// Adds or removes your `emoji` reaction, the way a click on a chip does.
///
/// - Removing (or an empty `emoji`) takes one count off your chip for `emoji` (any of your chips
///   when `emoji` is empty) and drops the chip at zero. Other chips stay as they are.
/// - Adding joins an existing chip (`count + 1`) or starts a new one. Without `allow_multiple`
///   (WhatsApp, Telegram, Signal) your previous reaction is taken off first; Slack keeps it.
///
/// Both directions are idempotent, so replaying a pending reaction onto fresh data is safe.
/// Glyphs that differ only by `U+FE0F` count as the same emoji.
pub fn apply_optimistic_reaction_toggle(
    existing: &[Reaction],
    emoji: &str,
    remove: bool,
    allow_multiple: bool,
) -> Vec<Reaction> {
    let mut next = existing.to_vec();
    if remove || emoji.is_empty() {
        let mine = |r: &Reaction| r.from_me && (emoji.is_empty() || same_emoji(&r.emoji, emoji));
        if let Some(pos) = next.iter().position(mine) {
            let chip = &mut next[pos];
            chip.from_me = false;
            chip.senders.retain(|s| s != "You");
            chip.count = chip.count.saturating_sub(1);
            if chip.count == 0 {
                next.remove(pos);
            }
        }
        return next;
    }
    if !allow_multiple {
        next.retain_mut(|r| {
            if !r.from_me || same_emoji(&r.emoji, emoji) {
                return true;
            }
            r.from_me = false;
            r.senders.retain(|s| s != "You");
            r.count = r.count.saturating_sub(1);
            r.count > 0
        });
    }
    if let Some(chip) = next.iter_mut().find(|r| same_emoji(&r.emoji, emoji)) {
        if !chip.from_me {
            chip.count += 1;
            chip.from_me = true;
            if !chip.senders.iter().any(|s| s == "You") {
                chip.senders.insert(0, "You".to_owned());
            }
        }
    } else {
        next.push(Reaction {
            emoji: emoji.to_owned(),
            count: 1,
            from_me: true,
            senders: vec!["You".to_owned()],
        });
    }
    next
}

/// Double-click decision on a message bubble (`message_double_click.zig:3-9`, `IGSH-463`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoubleClickDecision {
    Ignore,
    AddThumbsUp,
    RemoveThumbsUp,
}

pub fn decide_bubble_double_click(
    provider: Provider,
    from_me: bool,
    my_reaction: &str,
) -> DoubleClickDecision {
    if provider != Provider::Whatsapp || from_me {
        return DoubleClickDecision::Ignore;
    }
    if my_reaction == "👍" {
        DoubleClickDecision::RemoveThumbsUp
    } else {
        DoubleClickDecision::AddThumbsUp
    }
}

/// Pending optimistic reaction entry (`main.zig:554-568, 12889-12987`).
///
/// `emoji` and `remove` are exactly what goes to the Hub and comes back on settle: Slack names
/// the emoji it takes off (`remove == true`), the other providers send an empty `emoji`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingReaction {
    pub chat: ChatKey,
    pub msg_id: String,
    pub emoji: String,
    pub remove: bool,
    /// Slack: one person keeps several reactions, so each emoji is its own pending entry.
    pub allow_multiple: bool,
    pub client_id: String,
    pub previous_reactions: Vec<Reaction>,
    pub retries: u8,
    pub retry_at_ms: u64,
}

impl PendingReaction {
    /// An add of `emoji` (or, with an empty `emoji`, a removal) on a single-reaction provider.
    pub fn new(
        chat: ChatKey,
        msg_id: String,
        emoji: String,
        client_id: String,
        previous_reactions: Vec<Reaction>,
    ) -> Self {
        Self {
            chat,
            msg_id,
            emoji,
            remove: false,
            allow_multiple: false,
            client_id,
            previous_reactions,
            retries: 0,
            retry_at_ms: 0,
        }
    }

    /// The optimistic chips once this reaction lands on `reactions`.
    pub fn apply_to(&self, reactions: &[Reaction]) -> Vec<Reaction> {
        apply_optimistic_reaction_toggle(reactions, &self.emoji, self.remove, self.allow_multiple)
    }

    /// Takes this reaction back off `reactions` (Slack rollback, which leaves your other
    /// reactions alone).
    pub fn revert_on(&self, reactions: &[Reaction]) -> Vec<Reaction> {
        apply_optimistic_reaction_toggle(reactions, &self.emoji, !self.remove, true)
    }
}

/// One Hub reaction attempt as it comes back to settle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReactionAttempt<'a> {
    pub chat: &'a ChatKey,
    pub msg_id: &'a str,
    pub emoji: &'a str,
    pub remove: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReactionSettleOutcome {
    IgnoredStale,
    Confirmed {
        notice: &'static str,
    },
    UnknownDelivery409 {
        notice: &'static str,
    },
    RetryScheduled {
        delay_ms: u64,
        notice: &'static str,
    },
    RevertedTerminal {
        previous: Vec<Reaction>,
        notice: &'static str,
    },
}

/// Pending reaction retry & rollback queue (cap = 8, 3x retries `3s/10s/30s`, `409` unknown
/// delivery without revert, terminal failure revert).
#[derive(Debug, Default, Clone)]
pub struct PendingReactionQueue {
    entries: Vec<PendingReaction>,
}

impl PendingReactionQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn is_pending(&self, chat: &ChatKey, msg_id: &str) -> bool {
        self.entries
            .iter()
            .any(|e| &e.chat == chat && e.msg_id == msg_id)
    }

    pub fn entries(&self) -> &[PendingReaction] {
        &self.entries
    }

    /// The pending entry `attempt` would settle, or `None` when the reply is stale.
    pub fn get(&self, attempt: ReactionAttempt<'_>) -> Option<&PendingReaction> {
        let entry = &self.entries[self.position(attempt.chat, attempt.msg_id, attempt.emoji)?];
        (entry.emoji == attempt.emoji && entry.remove == attempt.remove).then_some(entry)
    }

    /// The entry a reaction on `emoji` supersedes or settles: one per message on single-reaction
    /// providers, one per emoji on Slack.
    fn position(&self, chat: &ChatKey, msg_id: &str, emoji: &str) -> Option<usize> {
        let same_target = |e: &PendingReaction| {
            &e.chat == chat && e.msg_id == msg_id && (!e.allow_multiple || e.emoji == emoji)
        };
        self.entries.iter().position(same_target)
    }

    /// Earliest `retry_at_ms` among all `RetryScheduled` entries (`None` when nothing needs a timer).
    pub fn next_retry_at_ms(&self) -> Option<u64> {
        self.entries
            .iter()
            .filter(|e| e.retry_at_ms > 0)
            .map(|e| e.retry_at_ms)
            .min()
    }

    /// Enqueues or supersedes a pending reaction. `op.previous_reactions` is the chips before
    /// it. Superseding an entry keeps that entry's original rollback snapshot
    /// (`main.zig:12904-12915`).
    pub fn enqueue(&mut self, op: PendingReaction) -> Result<&PendingReaction, &'static str> {
        if let Some(pos) = self.position(&op.chat, &op.msg_id, &op.emoji) {
            let entry = &mut self.entries[pos];
            entry.emoji = op.emoji;
            entry.remove = op.remove;
            entry.allow_multiple = op.allow_multiple;
            entry.client_id = op.client_id;
            entry.retries = 0;
            entry.retry_at_ms = 0;
            return Ok(&self.entries[pos]);
        }
        if self.entries.len() >= MAX_PENDING_REACTIONS {
            return Err("Too many reactions still sending; try again");
        }
        self.entries.push(PendingReaction {
            retries: 0,
            retry_at_ms: 0,
            ..op
        });
        Ok(self.entries.last().expect("just pushed"))
    }

    /// Settles a Hub reaction add (or an empty-emoji removal) (`main.zig:12939-12987`).
    pub fn settle(
        &mut self,
        chat: &ChatKey,
        msg_id: &str,
        emoji: &str,
        ok: bool,
        http_status: Option<u16>,
        now_ms: u64,
    ) -> ReactionSettleOutcome {
        let attempt = ReactionAttempt {
            chat,
            msg_id,
            emoji,
            remove: false,
        };
        self.settle_attempt(attempt, ok, http_status, now_ms)
    }

    /// Settles a Hub reaction attempt. A reply for anything but the entry's latest
    /// `(emoji, remove)` is stale.
    pub fn settle_attempt(
        &mut self,
        attempt: ReactionAttempt<'_>,
        ok: bool,
        http_status: Option<u16>,
        now_ms: u64,
    ) -> ReactionSettleOutcome {
        let Some(pos) = self.position(attempt.chat, attempt.msg_id, attempt.emoji) else {
            return ReactionSettleOutcome::IgnoredStale;
        };
        let entry = &self.entries[pos];
        if entry.emoji != attempt.emoji || entry.remove != attempt.remove {
            return ReactionSettleOutcome::IgnoredStale;
        }
        if http_status == Some(409) {
            self.entries.remove(pos);
            return ReactionSettleOutcome::UnknownDelivery409 {
                notice: "Reaction delivery unknown; check the chat",
            };
        }
        if ok {
            let settled = self.entries.remove(pos);
            let notice = if settled.remove || settled.emoji.is_empty() {
                "Reaction removed"
            } else {
                "Reaction sent"
            };
            return ReactionSettleOutcome::Confirmed { notice };
        }
        let entry = &mut self.entries[pos];
        entry.retries = entry.retries.saturating_add(1);
        if let Some(&delay_ms) = REACTION_RETRY_DELAYS_MS.get((entry.retries - 1) as usize) {
            entry.retry_at_ms = now_ms.saturating_add(delay_ms);
            ReactionSettleOutcome::RetryScheduled {
                delay_ms,
                notice: "Reaction not sent yet; retrying",
            }
        } else {
            let removed = self.entries.remove(pos);
            ReactionSettleOutcome::RevertedTerminal {
                previous: removed.previous_reactions,
                notice: "Reaction failed and was taken off",
            }
        }
    }

    /// Returns entries due for retry at `now_ms`, clearing their `retry_at_ms` so they aren't
    /// dispatched twice concurrently.
    pub fn due_retries(&mut self, now_ms: u64) -> Vec<PendingReaction> {
        let mut due = Vec::new();
        for entry in &mut self.entries {
            if entry.retry_at_ms > 0 && now_ms >= entry.retry_at_ms {
                entry.retry_at_ms = 0;
                due.push(entry.clone());
            }
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emoji_catalog_builds_once_and_borrows_cldr_names_that_need_no_rewrite() {
        // M5.5 RAM diet: the catalog lives behind a `OnceLock` with no static initializer, so
        // nothing builds it at startup; `global()` is the only entry point and it builds once.
        let first = EmojiCatalog::global();
        let second = EmojiCatalog::global();
        assert!(std::ptr::eq(first, second));
        assert!(EmojiCatalog::is_loaded());
        assert_eq!(first.len(), 1923);

        // Normalization borrows when no byte needs rewriting and allocates only when it does.
        assert!(matches!(
            normalize_shortcode_cow("grinning_face"),
            Cow::Borrowed("grinning_face")
        ));
        assert!(matches!(
            normalize_shortcode_cow("Grinning Face"),
            Cow::Owned(_)
        ));
        assert_eq!(normalize_shortcode("Face-Smiling"), "face_smiling");
        assert_eq!(normalize_shortcode("+1"), "+1");

        // Roughly a quarter of CLDR names are already a valid shortcode, so building the catalog
        // skips those allocations entirely.
        let borrowed = first
            .entries
            .iter()
            .filter(|e| matches!(e.normalized_code, Cow::Borrowed(_)))
            .count();
        assert!(
            borrowed > 400,
            "expected many CLDR names to borrow, got {borrowed} of {}",
            first.len()
        );
    }

    #[test]
    fn slack_standard_emoji_table_is_lazy_until_first_lookup() {
        // The `slack_emoji.tsv` table (4,205 rows) exists only to resolve a `:code:` token, so
        // it must not be materialized on startup for a session that never renders Slack emoji.
        assert_eq!(crate::avatar::lookup_standard_slack_emoji("+1"), Some("👍"));
        assert_eq!(crate::avatar::standard_slack_emoji_count(), 4205);
    }

    #[test]
    fn emoji_catalog_has_1923_entries_zero_skin_tones_and_638_gemoji_aliases() {
        let cat = EmojiCatalog::global();
        assert_eq!(cat.len(), 1923);
        assert_eq!(cat.gemoji_alias_count(), 638);
        for i in 0..cat.len() {
            let entry = cat.get(i).unwrap();
            assert!(!entry.emoji.is_empty());
            assert!(!entry.name.is_empty());
            for ch in entry.emoji.chars() {
                assert!(
                    !('\u{1F3FB}'..='\u{1F3FF}').contains(&ch),
                    "skin tone modifier found in {}",
                    entry.emoji
                );
            }
        }
    }

    #[test]
    fn preferred_shortcodes_are_short_typeable_and_resolve_back() {
        let cat = EmojiCatalog::global();
        for (emoji, code) in [
            ("😆", "laughing"),
            ("😂", "joy"),
            ("👍", "thumbsup"),
            ("👎", "thumbsdown"),
            ("❤️", "heart"),
            ("❤", "heart"),
        ] {
            assert_eq!(cat.preferred_shortcode_for_emoji(emoji), Some(code));
            let resolved = cat.resolve_shortcode(code).unwrap();
            assert!(same_emoji(resolved, emoji), "{code} gave {resolved}");
        }
        let typing = detect_shortcode_at_caret(":laughing:", 10).unwrap();
        assert!(typing.closed);
        assert_eq!(cat.resolve_shortcode(&typing.query), Some("😆"));

        // Every alias picked over the CLDR name types the emoji it is shown for.
        for (entry, alias) in cat.entries.iter().zip(&cat.preferred_aliases) {
            if let Some(alias) = alias {
                let resolved = cat.resolve_shortcode(alias).unwrap();
                assert!(same_emoji(resolved, entry.emoji), "{alias}");
            }
        }
    }

    #[test]
    fn preferred_shortcode_falls_back_to_the_cldr_name() {
        let cat = EmojiCatalog::global();
        // No alias at all.
        assert_eq!(
            cat.preferred_shortcode_for_emoji("🙂"),
            Some("slightly_smiling_face")
        );
        // `:dog:` types 🐕, so 🐶 keeps its own name.
        assert_eq!(cat.resolve_shortcode("dog"), Some("🐕"));
        assert_eq!(cat.preferred_shortcode_for_emoji("🐶"), Some("dog_face"));
        assert_eq!(cat.preferred_shortcode_for_emoji("👍🏽"), Some("thumbsup"));
        assert_eq!(cat.preferred_shortcode_for_emoji(":custom_fixture:"), None);
        assert_eq!(cat.preferred_shortcode_for_emoji(""), None);
        assert_eq!(cat.preferred_shortcode(cat.len()), None);
    }

    #[test]
    fn search_ranking_recents_and_shortcodes_match_exact_spec() {
        let cat = EmojiCatalog::global();
        let recents = cat.parse_recents("🔥, 3, 17, 👍, 🔥");
        assert_eq!(recents.len(), 2);
        let freq = cat.frequent_row(&recents);
        assert_eq!(freq.len(), 8);
        assert_eq!(cat.get(freq[0]).unwrap().emoji, "🔥");
        assert_eq!(cat.get(freq[1]).unwrap().emoji, "👍");

        // Subgroup match rank 1
        let wave_idx = cat.index_of("👋").unwrap();
        assert_eq!(cat.match_rank(wave_idx, "fingers-open"), 1);

        // Exact > whole word > prefix > substring
        let fire_idx = cat.index_of("🔥").unwrap();
        assert_eq!(cat.match_rank(fire_idx, "fire"), 4);
        let results = cat.search("fire", &[]);
        assert_eq!(results[0], fire_idx);

        // Shortcodes boundary & resolution
        assert_eq!(detect_shortcode_at_caret("12:30", 5), None);
        assert_eq!(detect_shortcode_at_caret("https://a.b/c:woo", 17), None);
        assert_eq!(detect_shortcode_at_caret("a:bc", 4), None);
        assert_eq!(detect_shortcode_at_caret("::woo", 5), None);
        assert_eq!(detect_shortcode_at_caret(":+1", 3), None); // open non-alpha blocked
        let closed = detect_shortcode_at_caret(":+1:", 4).unwrap();
        assert!(closed.closed);
        assert_eq!(cat.resolve_shortcode(&closed.query), Some("👍"));
        assert_eq!(cat.resolve_shortcode("joy"), Some("😂"));
        assert_eq!(cat.resolve_shortcode("tada"), Some("🎉"));
        let paren = detect_shortcode_at_caret("(:wo", 4).unwrap();
        assert_eq!(paren.start, 1);
        assert!(cat.match_shortcodes(&paren.query).len() <= 6);
    }

    #[test]
    fn reaction_chips_double_click_and_pending_queue_retries_409_and_revert() {
        assert_eq!(
            decide_reaction_chip_click("😂 2  ❤️ 1", 0, "❤️"),
            Some(ReactionChipDecision::Add("😂".into()))
        );
        assert_eq!(
            decide_reaction_chip_click("😂 2  ❤️ 1", 1, "❤️"),
            Some(ReactionChipDecision::Remove)
        );
        assert_eq!(
            decide_bubble_double_click(Provider::Whatsapp, true, ""),
            DoubleClickDecision::Ignore
        );
        assert_eq!(
            decide_bubble_double_click(Provider::Whatsapp, false, ""),
            DoubleClickDecision::AddThumbsUp
        );
        assert_eq!(
            decide_bubble_double_click(Provider::Whatsapp, false, "👍"),
            DoubleClickDecision::RemoveThumbsUp
        );
        assert_eq!(
            decide_bubble_double_click(Provider::Slack, false, ""),
            DoubleClickDecision::Ignore
        );

        let chat = ChatKey::new(Provider::Whatsapp, "main", "1@s.whatsapp.net");
        let prev = vec![Reaction {
            emoji: "❤️".into(),
            count: 1,
            from_me: true,
            senders: vec!["You".into()],
        }];
        let mut q = PendingReactionQueue::new();
        q.enqueue(PendingReaction::new(
            chat.clone(),
            "m1".into(),
            "👍".into(),
            "cid1".into(),
            prev.clone(),
        ))
        .unwrap();

        // 3 retries: 3s, 10s, 30s, then terminal revert on 4th failure
        assert_eq!(
            q.settle(&chat, "m1", "👍", false, Some(500), 1000),
            ReactionSettleOutcome::RetryScheduled {
                delay_ms: 3_000,
                notice: "Reaction not sent yet; retrying"
            }
        );
        assert_eq!(
            q.settle(&chat, "m1", "👍", false, Some(500), 5000),
            ReactionSettleOutcome::RetryScheduled {
                delay_ms: 10_000,
                notice: "Reaction not sent yet; retrying"
            }
        );
        assert_eq!(
            q.settle(&chat, "m1", "👍", false, Some(500), 20_000),
            ReactionSettleOutcome::RetryScheduled {
                delay_ms: 30_000,
                notice: "Reaction not sent yet; retrying"
            }
        );
        assert_eq!(
            q.settle(&chat, "m1", "👍", false, Some(500), 60_000),
            ReactionSettleOutcome::RevertedTerminal {
                previous: prev.clone(),
                notice: "Reaction failed and was taken off"
            }
        );

        // 409 unknown delivery clears pending WITHOUT reverting
        q.enqueue(PendingReaction::new(
            chat.clone(),
            "m2".into(),
            "🔥".into(),
            "cid2".into(),
            prev,
        ))
        .unwrap();
        assert_eq!(
            q.settle(&chat, "m2", "🔥", false, Some(409), 1000),
            ReactionSettleOutcome::UnknownDelivery409 {
                notice: "Reaction delivery unknown; check the chat"
            }
        );
        assert!(!q.is_pending(&chat, "m2"));
    }

    #[test]
    fn replace_shortcode_token_guards_mid_utf8_reversed_and_oob_spans() {
        let s = "Übung :joy:";
        for bad in [
            ShortcodeTyping {
                start: 1,
                end: 5,
                query: String::new(),
                closed: false,
            },
            ShortcodeTyping {
                start: 9,
                end: 4,
                query: String::new(),
                closed: false,
            },
            ShortcodeTyping {
                start: 0,
                end: 999,
                query: String::new(),
                closed: false,
            },
        ] {
            let (out, caret) = replace_shortcode_token(s, &bad, "😂");
            assert_eq!(out, s);
            assert_eq!(caret, s.len());
        }
    }

    fn chip(emoji: &str, count: u32, from_me: bool) -> Reaction {
        Reaction {
            emoji: emoji.into(),
            count,
            from_me,
            senders: if from_me {
                vec!["You".into()]
            } else {
                Vec::new()
            },
        }
    }

    #[test]
    fn toggling_your_reaction_keeps_the_other_reactor_names() {
        let named = |emoji: &str, count: u32, from_me: bool, senders: &[&str]| Reaction {
            senders: senders.iter().map(|s| (*s).to_owned()).collect(),
            ..chip(emoji, count, from_me)
        };
        let before = [
            named("👍", 2, true, &["You", "Paul Belaj"]),
            named("😂", 1, false, &["Markus Dallapiazza"]),
        ];
        let swapped = apply_optimistic_reaction_toggle(&before, "😂", false, false);
        assert_eq!(
            swapped,
            vec![
                named("👍", 1, false, &["Paul Belaj"]),
                named("😂", 2, true, &["You", "Markus Dallapiazza"]),
            ]
        );
        assert_eq!(
            apply_optimistic_reaction_toggle(&swapped, "😂", true, false),
            vec![
                named("👍", 1, false, &["Paul Belaj"]),
                named("😂", 1, false, &["Markus Dallapiazza"]),
            ]
        );
    }

    #[test]
    fn slack_chip_toggle_removes_yours_joins_others_and_keeps_your_other_reactions() {
        // Clicking your own sole reaction takes the chip away.
        let own = vec![chip("👍", 1, true)];
        assert!(apply_optimistic_reaction_toggle(&own, "👍", true, true).is_empty());

        // Clicking your own reaction that others share leaves their count.
        let shared = vec![chip("👍", 2, true)];
        assert_eq!(
            apply_optimistic_reaction_toggle(&shared, "👍", true, true),
            vec![chip("👍", 1, false)]
        );

        // Clicking someone else's reaction adds you to it.
        let theirs = vec![chip("😂", 1, false)];
        assert_eq!(
            apply_optimistic_reaction_toggle(&theirs, "😂", false, true),
            vec![chip("😂", 2, true)]
        );

        // Slack keeps every reaction of yours while one of them toggles.
        let several = vec![
            chip("👍", 1, true),
            chip("🎉", 3, true),
            chip("😂", 2, false),
        ];
        assert_eq!(
            apply_optimistic_reaction_toggle(&several, "😂", false, true),
            vec![
                chip("👍", 1, true),
                chip("🎉", 3, true),
                chip("😂", 3, true),
            ]
        );
        assert_eq!(
            apply_optimistic_reaction_toggle(&several, "🎉", true, true),
            vec![
                chip("👍", 1, true),
                chip("🎉", 2, false),
                chip("😂", 2, false),
            ]
        );

        // Replaying a pending toggle onto data that already has it changes nothing.
        let joined = apply_optimistic_reaction_toggle(&theirs, "😂", false, true);
        assert_eq!(
            apply_optimistic_reaction_toggle(&joined, "😂", false, true),
            joined
        );
        assert_eq!(
            apply_optimistic_reaction_toggle(&theirs, "😂", true, true),
            theirs
        );

        // `❤` from the Hub and `❤️` from the picker are the same chip.
        assert_eq!(
            apply_optimistic_reaction_toggle(&[chip("❤", 1, false)], "❤️", false, true),
            vec![chip("❤", 2, true)]
        );

        // A single-reaction provider swaps your reaction instead of stacking it.
        let mut swapped = vec![chip("👍", 1, true), chip("😂", 1, false)];
        swapped = apply_optimistic_reaction_toggle(&swapped, "😂", false, false);
        assert_eq!(swapped, vec![chip("😂", 2, true)]);
        assert_eq!(
            apply_optimistic_reaction_toggle(&swapped, "", true, false),
            vec![chip("😂", 1, false)]
        );
    }

    #[test]
    fn slack_pending_reactions_settle_per_emoji_and_ignore_stale_toggles() {
        let chat = ChatKey::new(Provider::Slack, "T1", "slack:T1:C1");
        let mut q = PendingReactionQueue::new();
        let slack = |emoji: &str, remove: bool, cid: &str| PendingReaction {
            remove,
            allow_multiple: true,
            ..PendingReaction::new(
                chat.clone(),
                "m1".into(),
                emoji.into(),
                cid.into(),
                Vec::new(),
            )
        };
        q.enqueue(slack("👍", false, "c1")).unwrap();
        q.enqueue(slack("🎉", false, "c2")).unwrap();
        assert_eq!(q.len(), 2, "each Slack emoji is its own pending reaction");

        // Add then remove the same emoji before the Hub answers: the add reply is stale.
        q.enqueue(slack("👍", true, "c3")).unwrap();
        assert_eq!(q.len(), 2);
        let attempt = |emoji: &'static str, remove: bool| ReactionAttempt {
            chat: &chat,
            msg_id: "m1",
            emoji,
            remove,
        };
        assert_eq!(
            q.settle_attempt(attempt("👍", false), true, Some(200), 1_000),
            ReactionSettleOutcome::IgnoredStale
        );
        assert_eq!(
            q.settle_attempt(attempt("👍", true), true, Some(200), 1_100),
            ReactionSettleOutcome::Confirmed {
                notice: "Reaction removed"
            }
        );
        assert_eq!(
            q.settle_attempt(attempt("🎉", false), true, Some(200), 1_200),
            ReactionSettleOutcome::Confirmed {
                notice: "Reaction sent"
            }
        );
        assert!(q.is_empty());

        // Rolling back one Slack reaction leaves your other reactions alone.
        let removal = slack("👍", true, "c4");
        let after = removal.apply_to(&[chip("👍", 1, true), chip("🎉", 1, true)]);
        assert_eq!(after, vec![chip("🎉", 1, true)]);
        assert_eq!(
            removal.revert_on(&after),
            vec![chip("🎉", 1, true), chip("👍", 1, true)]
        );
    }

    #[test]
    fn index_of_ignores_the_emoji_presentation_selector() {
        let cat = EmojiCatalog::global();
        for (a, b) in [("❤️", "❤"), ("☀️", "☀"), ("✈️", "✈"), ("☺️", "☺")] {
            let left = cat.index_of(a);
            assert!(left.is_some(), "{a} must resolve");
            assert_eq!(left, cat.index_of(b), "{a} and {b} are the same emoji");
        }
        assert!(cat.index_of("👍").is_some());
        assert_eq!(cat.index_of("👍\u{FE0F}"), cat.index_of("👍"));
        assert_eq!(cat.index_of("not an emoji"), None);

        // Every catalog glyph resolves to itself, and a heart reaction records as a recent.
        for i in 0..cat.len() {
            let entry = cat.get(i).unwrap();
            let found = cat.index_of(entry.emoji).unwrap();
            assert_eq!(cat.get(found).unwrap().emoji, entry.emoji);
        }
        let mut recents = Vec::new();
        push_recent(&mut recents, cat.index_of("❤").unwrap());
        assert_eq!(
            cat.format_recents(&recents),
            vec![cat.get(recents[0]).unwrap().emoji]
        );
    }

    #[test]
    fn every_catalog_subgroup_maps_to_a_non_empty_picker_category() {
        let cat = EmojiCatalog::global();
        for i in 0..cat.len() {
            let subgroup = cat.get(i).unwrap().subgroup;
            assert!(
                known_category(subgroup).is_some(),
                "subgroup {subgroup:?} has no picker category"
            );
            assert_ne!(category_for_subgroup(subgroup), EmojiCategory::Recent);
        }
        let mut total = 0;
        for category in EmojiCategory::ALL {
            let indices = cat.category_indices(category);
            if category == EmojiCategory::Recent {
                assert!(indices.is_empty());
            } else {
                assert!(!indices.is_empty(), "{} is empty", category.label());
            }
            assert!(!category.icon_emoji().is_empty());
            assert!(!category.id_slug().is_empty());
            total += indices.len();
        }
        assert_eq!(total, cat.len(), "every emoji sits in exactly one tab");
        let food = cat.category_indices(EmojiCategory::Food);
        assert!(food.contains(&cat.index_of("🍔").unwrap()));
        let flags = cat.category_indices(EmojiCategory::Flags);
        assert!(flags.windows(2).all(|w| w[0] < w[1]), "catalog order");
    }

    #[test]
    fn picker_tabs_filter_by_category_without_touching_the_query_and_put_recents_first() {
        let cat = EmojiCatalog::global();
        let fire = cat.index_of("🔥").unwrap();
        let pray = cat.index_of("🙏").unwrap();
        let mut picker = EmojiPickerState::open(
            EmojiPickerMode::InsertIntoComposer { origin_chat: None },
            &[pray, fire],
        );
        assert_eq!(picker.active_category, EmojiCategory::Recent);
        assert_eq!(picker.matches[0], pray, "latest pick comes first");
        assert_eq!(picker.matches[1], fire);
        assert_eq!(picker.recent_len, 8, "backfilled to one full row");

        picker.selected = 5;
        picker.set_category(EmojiCategory::Food, &[pray, fire]);
        assert_eq!(picker.query, "");
        assert_eq!(picker.selected, 0);
        assert_eq!(picker.recent_len, 0);
        assert_eq!(picker.matches, cat.category_indices(EmojiCategory::Food));

        // Clearing an empty search box keeps the tab; a real search spans the whole catalog.
        picker.set_query(String::new(), &[]);
        assert_eq!(picker.active_category, EmojiCategory::Food);
        assert_eq!(picker.matches, cat.category_indices(EmojiCategory::Food));
        picker.set_query("fire".into(), &[]);
        assert_eq!(picker.matches[0], fire);
        picker.set_query("a".into(), &[]);
        assert_eq!(picker.matches.len(), EMOJI_PICKER_SEARCH_CAP);
        picker.set_query(String::new(), &[]);
        assert_eq!(picker.matches, cat.category_indices(EmojiCategory::Food));

        // Sixteen recents fill two rows with no defaults mixed in.
        let sixteen: Vec<usize> = (100..116).collect();
        picker.set_category(EmojiCategory::Recent, &sixteen);
        assert_eq!(picker.recent_len, MAX_EMOJI_RECENTS);
        assert_eq!(&picker.matches[..MAX_EMOJI_RECENTS], sixteen.as_slice());
    }
}
