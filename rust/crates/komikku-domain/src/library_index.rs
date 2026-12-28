//! Stateful in-memory library index: trigram-accelerated substring/fuzzy
//! search over the whole library, returning compact manga-id rankings.
//!
//! Kotlin keeps the database and all query semantics (field operators,
//! namespace components, tracker filters, metadata sources). This index is
//! only consulted for plain-text queries (see the guarded call site in
//! `LibraryScreenModel.filterLibrary`): Kotlin syncs a snapshot of the
//! visible library (binary codec, [encode_entries]) and asks for ordered
//! ids, so no manga objects cross JNI per search. Any failure (index
//! never synced, decode error) yields `None`/empty in the FFI layer and
//! Kotlin falls back to its existing search engine untouched.
//!
//! The index lives behind one [std::sync::Mutex]; searches are short
//! (trigram candidate narrowing on 1–5k entries) and sync happens on the
//! library-flow emission cadence, not per keystroke.

use crate::binary::{Reader, Writer};
use crate::{fuzzy_score, natural_cmp, normalize_title};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibraryEntry {
    pub id: i64,
    pub source_id: i64,
    pub unread_count: i64,
    pub read_count: i64,
    pub last_read_at: i64,
    pub last_update_at: i64,
    pub status: i64,
    pub favorite: bool,
    pub category_ids: Vec<i64>,
    pub title: String,
    pub author: String,
    pub artist: String,
    pub description: String,
    pub source_name: String,
    pub aliases: Vec<String>,
    pub genres: Vec<String>,
}

#[derive(Clone, Debug)]
struct IndexedEntry {
    entry: LibraryEntry,
    title_norm: String,
    search_text: String,
}

pub struct LibraryIndex {
    entries: HashMap<i64, IndexedEntry>,
    trigrams: HashMap<String, Vec<i64>>,
}

impl Default for LibraryIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl LibraryIndex {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
            trigrams: HashMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.trigrams.clear();
    }

    pub fn replace_all(&mut self, entries: Vec<LibraryEntry>) {
        self.clear();
        self.upsert(entries);
    }

    pub fn upsert(&mut self, entries: Vec<LibraryEntry>) {
        for entry in entries {
            if let Some(old) = self.entries.remove(&entry.id) {
                self.remove_trigrams(&old);
            }
            let indexed = index_entry(entry);
            for trigram in trigrams_of(&indexed.search_text) {
                self.trigrams.entry(trigram).or_default().push(indexed.entry.id);
            }
            self.entries.insert(indexed.entry.id, indexed);
        }
    }

    pub fn delete(&mut self, ids: &[i64]) {
        for id in ids {
            if let Some(old) = self.entries.remove(id) {
                self.remove_trigrams(&old);
            }
        }
    }

    fn remove_trigrams(&mut self, indexed: &IndexedEntry) {
        for trigram in trigrams_of(&indexed.search_text) {
            if let Some(bucket) = self.trigrams.get_mut(&trigram) {
                bucket.retain(|candidate| *candidate != indexed.entry.id);
                if bucket.is_empty() {
                    self.trigrams.remove(&trigram);
                }
            }
        }
    }

    /// Searches with AND semantics over whitespace-separated query words
    /// (mirroring Kotlin's component matching): every word must hit the
    /// title, the joined search text, or fuzzily match it. Returns manga
    /// ids ordered by `sort_mode` (0 relevance, 1 title, 2 last read desc,
    /// 3 last update desc, 4 unread desc). `category_id`/`source_id` < 0
    /// disable those filters.
    pub fn search(
        &self,
        query: &str,
        sort_mode: u8,
        unread_only: bool,
        category_id: i64,
        source_id: i64,
    ) -> Vec<i64> {
        let query_norm = normalize_title(query);
        let words: Vec<String> = query_norm
            .split(' ')
            .filter(|word| !word.is_empty())
            .map(str::to_string)
            .collect();

        let candidates: Vec<i64> = if words.is_empty() {
            self.entries.keys().copied().collect()
        } else {
            match self.rarest_trigram_bucket(&words) {
                Some(bucket) => bucket,
                None => self.entries.keys().copied().collect(),
            }
        };

        let mut scored: Vec<(i64, i64, &IndexedEntry)> = Vec::new();
        for id in candidates {
            let Some(indexed) = self.entries.get(&id) else {
                continue;
            };
            let entry = &indexed.entry;
            if unread_only && entry.unread_count <= 0 {
                continue;
            }
            if category_id >= 0 && !entry.category_ids.contains(&category_id) {
                continue;
            }
            if source_id >= 0 && entry.source_id != source_id {
                continue;
            }
            let mut score: i64 = 0;
            let mut matches = true;
            for word in &words {
                match word_score(word, indexed) {
                    Some(points) => score += points,
                    None => {
                        matches = false;
                        break;
                    }
                }
            }
            if matches {
                scored.push((id, score, indexed));
            }
        }

        match sort_mode {
            1 => scored.sort_by(|a, b| {
                natural_cmp(&a.2.title_norm, &b.2.title_norm).then_with(|| a.0.cmp(&b.0))
            }),
            2 => scored.sort_by(|a, b| b.2.entry.last_read_at.cmp(&a.2.entry.last_read_at)),
            3 => scored.sort_by(|a, b| b.2.entry.last_update_at.cmp(&a.2.entry.last_update_at)),
            4 => scored.sort_by(|a, b| {
                b.2.entry
                    .unread_count
                    .cmp(&a.2.entry.unread_count)
                    .then_with(|| natural_cmp(&a.2.title_norm, &b.2.title_norm))
            }),
            _ => scored.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| natural_cmp(&a.2.title_norm, &b.2.title_norm))
                    .then_with(|| a.0.cmp(&b.0))
            }),
        }
        scored.into_iter().map(|(id, _, _)| id).collect()
    }

    fn rarest_trigram_bucket(&self, words: &[String]) -> Option<Vec<i64>> {
        let mut rarest: Option<&Vec<i64>> = None;
        for word in words {
            let chars: Vec<char> = word.chars().collect();
            if chars.len() < 3 {
                continue;
            }
            for window in chars.windows(3) {
                let trigram: String = window.iter().collect();
                if let Some(bucket) = self.trigrams.get(&trigram) {
                    if rarest.map(|current| bucket.len() < current.len()).unwrap_or(true) {
                        rarest = Some(bucket);
                    }
                }
            }
        }
        rarest.cloned()
    }
}

fn index_entry(entry: LibraryEntry) -> IndexedEntry {
    let title_norm = normalize_title(&entry.title);
    let mut parts: Vec<String> = vec![title_norm.clone()];
    for alias in &entry.aliases {
        parts.push(normalize_title(alias));
    }
    parts.push(normalize_title(&entry.author));
    parts.push(normalize_title(&entry.artist));
    for genre in &entry.genres {
        parts.push(normalize_title(genre));
    }
    parts.push(normalize_title(&entry.description));
    parts.push(normalize_title(&entry.source_name));
    let search_text = parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    IndexedEntry {
        entry,
        title_norm,
        search_text,
    }
}

fn trigrams_of(text: &str) -> HashSet<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut set = HashSet::new();
    if chars.len() >= 3 {
        for window in chars.windows(3) {
            set.insert(window.iter().collect::<String>());
        }
    }
    set
}

fn word_score(word: &str, indexed: &IndexedEntry) -> Option<i64> {
    if let Some(pos) = indexed.title_norm.find(word) {
        return Some(10_000 - pos as i64);
    }
    if let Some(pos) = indexed.search_text.find(word) {
        return Some(5_000 - pos as i64);
    }
    fuzzy_score(word, &indexed.search_text).map(|score| score as i64)
}

/// Process-wide shared index guarded by the downloader's FFI layer.
pub fn shared_index() -> &'static Mutex<LibraryIndex> {
    static INDEX: OnceLock<Mutex<LibraryIndex>> = OnceLock::new();
    INDEX.get_or_init(|| Mutex::new(LibraryIndex::new()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibSearchRequest {
    pub query: String,
    pub sort_mode: u8,
    pub unread_only: bool,
    pub category_id: i64,
    pub source_id: i64,
}

pub fn encode_entries(entries: &[LibraryEntry]) -> Vec<u8> {
    let mut writer = Writer::new();
    writer.u32(entries.len() as u32);
    for entry in entries {
        writer.i64(entry.id);
        writer.i64(entry.source_id);
        writer.i64(entry.unread_count);
        writer.i64(entry.read_count);
        writer.i64(entry.last_read_at);
        writer.i64(entry.last_update_at);
        writer.i64(entry.status);
        writer.u8(if entry.favorite { 1 } else { 0 });
        writer.u32(entry.category_ids.len() as u32);
        for category in &entry.category_ids {
            writer.i64(*category);
        }
        writer.string(&entry.title);
        writer.string(&entry.author);
        writer.string(&entry.artist);
        writer.string(&entry.description);
        writer.string(&entry.source_name);
        writer.string_list(&entry.aliases);
        writer.string_list(&entry.genres);
    }
    writer.into_vec()
}

pub fn decode_entries(bytes: &[u8]) -> Option<Vec<LibraryEntry>> {
    let mut reader = Reader::new(bytes);
    let count = reader.u32()? as usize;
    let mut entries = Vec::with_capacity(count.min(1_000_000));
    for _ in 0..count {
        let id = reader.i64()?;
        let source_id = reader.i64()?;
        let unread_count = reader.i64()?;
        let read_count = reader.i64()?;
        let last_read_at = reader.i64()?;
        let last_update_at = reader.i64()?;
        let status = reader.i64()?;
        let favorite = reader.u8()? != 0;
        let category_count = reader.u32()? as usize;
        let mut category_ids = Vec::with_capacity(category_count.min(1_000_000));
        for _ in 0..category_count {
            category_ids.push(reader.i64()?);
        }
        entries.push(LibraryEntry {
            id,
            source_id,
            unread_count,
            read_count,
            last_read_at,
            last_update_at,
            status,
            favorite,
            category_ids,
            title: reader.string()?,
            author: reader.string()?,
            artist: reader.string()?,
            description: reader.string()?,
            source_name: reader.string()?,
            aliases: reader.string_list()?,
            genres: reader.string_list()?,
        });
    }
    if reader.is_exhausted() {
        Some(entries)
    } else {
        None
    }
}

pub fn encode_search_request(request: &LibSearchRequest) -> Vec<u8> {
    let mut writer = Writer::new();
    writer.string(&request.query);
    writer.u8(request.sort_mode);
    writer.u8(if request.unread_only { 1 } else { 0 });
    writer.i64(request.category_id);
    writer.i64(request.source_id);
    writer.into_vec()
}

pub fn decode_search_request(bytes: &[u8]) -> Option<LibSearchRequest> {
    let mut reader = Reader::new(bytes);
    let request = LibSearchRequest {
        query: reader.string()?,
        sort_mode: reader.u8()?,
        unread_only: reader.u8()? != 0,
        category_id: reader.i64()?,
        source_id: reader.i64()?,
    };
    if reader.is_exhausted() {
        Some(request)
    } else {
        None
    }
}

pub fn encode_ids(ids: &[i64]) -> Vec<u8> {
    let mut writer = Writer::new();
    writer.ids(ids);
    writer.into_vec()
}

pub fn decode_ids(bytes: &[u8]) -> Option<Vec<i64>> {
    let mut reader = Reader::new(bytes);
    let ids = reader.ids()?;
    if reader.is_exhausted() {
        Some(ids)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn sample_entry(id: i64) -> LibraryEntry {
        LibraryEntry {
            id,
            source_id: 100 + (id % 3),
            unread_count: id % 17,
            read_count: id % 50,
            last_read_at: id * 1000,
            last_update_at: id * 2000,
            status: 0,
            favorite: id % 5 == 0,
            category_ids: vec![id % 4],
            title: format!("Solo Leveling {id}"),
            author: "Chugong".to_string(),
            artist: "Dubu".to_string(),
            description: "A weak hunter rises. {}".to_string(),
            source_name: "TestSource".to_string(),
            aliases: vec!["Na Honjaman Lebel-eob".to_string()],
            genres: vec!["Action".to_string(), "Fantasy".to_string()],
        }
    }

    #[test]
    fn entries_round_trip_through_binary_codec() {
        let entries = vec![sample_entry(1), sample_entry(2)];
        let mut first = entries[0].clone();
        first.title = "Na Honjaman Lebel-eob!".to_string();
        let encoded = encode_entries(&[first.clone(), entries[1].clone()]);
        assert_eq!(decode_entries(&encoded), Some(vec![first, entries[1].clone()]));
        // Truncation yields None, never a panic.
        for len in 0..encoded.len() {
            let _ = decode_entries(&encoded[..len]);
        }
        assert_eq!(decode_entries(&encoded[..encoded.len() - 1]), None);
    }

    #[test]
    fn search_substring_fuzzy_and_filters() {
        let mut index = LibraryIndex::new();
        index.replace_all((1..=200).map(sample_entry).collect());

        // Plain substring over title (42 and 142 both contain "42";
        // exact-position 42 ranks first).
        let hits = index.search("leveling 42", 0, false, -1, -1);
        assert_eq!(hits, vec![42, 142]);

        // Fuzzy typo tolerance through the trigram candidate path.
        let fuzzy = index.search("levling", 0, false, -1, -1);
        assert!(!fuzzy.is_empty(), "fuzzy search should find leveling titles");

        // Alias search.
        let alias_hits = index.search("honjaman", 0, false, -1, -1);
        assert_eq!(alias_hits.len(), 200);

        // Author/genre text is searchable.
        assert_eq!(index.search("chugong", 0, false, -1, -1).len(), 200);
        assert_eq!(index.search("fantasy", 0, false, -1, -1).len(), 200);

        // Category filter: ids divisible by 4 -> category 0.
        let categorized = index.search("", 0, false, 0, -1);
        assert_eq!(categorized.len(), 50);
        assert!(categorized.iter().all(|id| id % 4 == 0));

        // Source filter.
        let sourced = index.search("", 0, false, -1, 101);
        assert!(sourced.iter().all(|id| id % 3 == 1));

        // Unread-only filter excludes zero-unread entries (id % 17 == 0).
        let unread = index.search("", 0, true, -1, -1);
        assert!(unread.iter().all(|id| id % 17 != 0));
    }

    #[test]
    fn sort_modes_order_results() {
        let mut index = LibraryIndex::new();
        index.replace_all((1..=50).map(sample_entry).collect());

        let by_title = index.search("", 1, false, -1, -1);
        assert_eq!(by_title.first(), Some(&1));
        assert_eq!(by_title.last(), Some(&50));

        let by_unread = index.search("", 4, false, -1, -1);
        // unread = id % 17, so ids 16, 33, 50 tie at 16; title breaks ties.
        assert_eq!(by_unread.first(), Some(&16));

        let by_recent = index.search("", 3, false, -1, -1);
        assert_eq!(by_recent.first(), Some(&50));
    }

    #[test]
    fn upsert_and_delete_keep_trigrams_consistent() {
        let mut index = LibraryIndex::new();
        index.replace_all(vec![sample_entry(1)]);

        let mut renamed = sample_entry(1);
        renamed.title = "Omniscient Reader".to_string();
        renamed.aliases = Vec::new();
        index.upsert(vec![renamed]);

        assert!(index.search("leveling", 0, false, -1, -1).is_empty());
        assert_eq!(index.search("omniscient", 0, false, -1, -1), vec![1]);

        index.delete(&[1]);
        assert!(index.search("omniscient", 0, false, -1, -1).is_empty());
        assert_eq!(index.len(), 0);
    }

    #[test]
    fn search_scales_to_five_thousand_entries() {
        let mut index = LibraryIndex::new();
        index.replace_all((1..=5_000).map(sample_entry).collect());

        let started = Instant::now();
        let hits = index.search("leveling 4242", 0, false, -1, -1);
        let elapsed = started.elapsed();
        assert_eq!(hits, vec![4242]);
        // Generous bound: CI hosts vary wildly; this guards against
        // accidental full-text rescans blowing up, not micro-optimizing.
        assert!(elapsed.as_secs() < 5, "search took {elapsed:?}");
        eprintln!("library index: 5000-entry search in {elapsed:?} -> {hits:?}");
    }

    #[test]
    fn search_request_and_ids_round_trip() {
        let request = LibSearchRequest {
            query: "solo leveling".to_string(),
            sort_mode: 4,
            unread_only: true,
            category_id: 7,
            source_id: -1,
        };
        assert_eq!(
            decode_search_request(&encode_search_request(&request)),
            Some(request)
        );
        assert_eq!(decode_ids(&encode_ids(&[3, 1, 2])), Some(vec![3, 1, 2]));
    }
}
