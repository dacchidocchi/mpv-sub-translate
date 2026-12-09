use crate::error::Result;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;

#[derive(Clone, Debug)]
pub struct CueEntry {
    pub id: usize,
    pub raw_index: usize,
    pub leading_tags: String,
    pub inline_tags: Vec<String>,
    pub original: String,
    pub translated: Option<String>,
    pub end_sec: f64,
}

impl CueEntry {
    fn render_text(&self) -> Option<String> {
        let tr = self.translated.as_deref()?;
        let restored = restore_inline_ass_tags(tr, &self.inline_tags);
        let body = restored.replace("\r\n", "\\N").replace('\n', "\\N");
        Some(format!("{}{body}", self.leading_tags))
    }
}

pub struct SubDocument {
    header_lines: Vec<String>,
    raw_events: Vec<String>,
    cached_events: Vec<String>,
    pub entries: Vec<CueEntry>,
}

struct MaskedText {
    leading_tags: String,
    text: String,
    inline_tags: Vec<String>,
}

struct AssDialogue<'a> {
    prefix: &'a str,
    start_sec: f64,
    end_sec: f64,
    text: &'a str,
}

fn mask_ass_tags(raw: &str) -> MaskedText {
    let mut rest = raw;
    let mut leading_tags = String::new();
    while rest.starts_with('{') {
        let Some(end) = rest.find('}') else { break };
        leading_tags.push_str(&rest[..=end]);
        rest = &rest[end + 1..];
    }

    let mut text = String::with_capacity(rest.len());
    let mut inline_tags = Vec::new();
    while let Some(start) = rest.find('{') {
        text.push_str(&rest[..start]);
        let after = &rest[start..];
        let Some(end) = after.find('}') else {
            text.push_str(after);
            rest = "";
            break;
        };
        let idx = inline_tags.len();
        inline_tags.push(after[..=end].to_string());
        text.push_str(&format!("<T{idx}>"));
        rest = &after[end + 1..];
    }
    text.push_str(rest);

    MaskedText {
        leading_tags,
        text,
        inline_tags,
    }
}

fn restore_inline_ass_tags(text: &str, tags: &[String]) -> String {
    let mut out = text.to_string();
    for (idx, tag) in tags.iter().enumerate() {
        out = out.replace(&format!("<T{idx}>"), tag);
    }
    out
}

fn is_translatable_ass(text: &str, duration_sec: f64) -> bool {
    if text.contains("\\p1")
        || text.contains("\\p2")
        || text.contains("\\p3")
        || text.contains("\\p4")
    {
        return false;
    }
    let mut stripped = String::new();
    let mut in_tag = false;
    for ch in text.chars() {
        if ch == '{' {
            in_tag = true;
        } else if ch == '}' {
            in_tag = false;
        } else if !in_tag {
            stripped.push(ch);
        }
    }
    let clean = stripped.replace("\\N", " ").replace("\\n", " ");
    let alnum_count = clean.trim().chars().filter(|c| c.is_alphanumeric()).count();
    if alnum_count < 2 {
        return false;
    }
    if duration_sec < 0.15 && alnum_count <= 4 {
        return false;
    }
    true
}

fn parse_ass_timestamp(ts: &str) -> f64 {
    let mut parts = ts.trim().split(':');
    let h = parts
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let m = parts
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let s = parts
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    h * 3600.0 + m * 60.0 + s
}

fn split_ass_dialogue(line: &str) -> Option<AssDialogue<'_>> {
    let rest = line.strip_prefix("Dialogue:")?;
    let mut comma_positions = [0usize; 9];
    let mut found = 0;
    for (i, b) in rest.bytes().enumerate() {
        if b == b',' {
            comma_positions[found] = i;
            found += 1;
            if found == 9 {
                break;
            }
        }
    }
    if found < 9 {
        return None;
    }
    let start_str = &rest[comma_positions[0] + 1..comma_positions[1]];
    let end_str = &rest[comma_positions[1] + 1..comma_positions[2]];
    let text_offset = "Dialogue:".len() + comma_positions[8] + 1;
    Some(AssDialogue {
        prefix: &line[..text_offset],
        start_sec: parse_ass_timestamp(start_str),
        end_sec: parse_ass_timestamp(end_str),
        text: &line[text_offset..],
    })
}

impl SubDocument {
    pub fn new(partial_cache: Option<&Path>) -> Self {
        let cached_events = partial_cache
            .and_then(|p| fs::read_to_string(p).ok())
            .map(|content| {
                content
                    .lines()
                    .map(|l| l.trim_end_matches(['\r', '\n']))
                    .filter(|l| l.starts_with("Dialogue:") || l.starts_with("Comment:"))
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();

        Self {
            header_lines: Vec::new(),
            raw_events: Vec::new(),
            cached_events,
            entries: Vec::new(),
        }
    }

    /// Appends a streamed ASS line. Returns `true` if a pre-existing translation was restored from partial cache.
    pub fn push_ass_line(&mut self, line: &str) -> bool {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if !trimmed.starts_with("Dialogue:") && !trimmed.starts_with("Comment:") {
            if self.raw_events.is_empty() {
                self.header_lines.push(trimmed.to_string());
            }
            return false;
        }

        let raw_index = self.raw_events.len();
        self.raw_events.push(trimmed.to_string());

        let Some(dlg) = split_ass_dialogue(trimmed) else {
            return false;
        };
        let dur = (dlg.end_sec - dlg.start_sec).max(0.0);
        if !is_translatable_ass(dlg.text, dur) {
            return false;
        }

        let masked = mask_ass_tags(dlg.text);
        let restored = self
            .cached_events
            .get(raw_index)
            .and_then(|cached_line| split_ass_dialogue(cached_line))
            .map(|cached_dlg| mask_ass_tags(cached_dlg.text).text)
            .filter(|cached_text| !cached_text.is_empty() && *cached_text != masked.text);

        let was_restored = restored.is_some();
        self.entries.push(CueEntry {
            id: self.entries.len() + 1,
            raw_index,
            leading_tags: masked.leading_tags,
            inline_tags: masked.inline_tags,
            original: masked.text,
            translated: restored,
            end_sec: dlg.end_sec,
        });
        was_restored
    }

    pub fn next_batch(&self, time_pos: f64, limit: usize) -> Option<Vec<CueEntry>> {
        let start_idx = self
            .entries
            .iter()
            .position(|e| e.translated.is_none() && e.end_sec >= (time_pos - 2.0))
            .or_else(|| self.entries.iter().position(|e| e.translated.is_none()))?;

        let mut batch = Vec::new();
        let mut seen_texts = HashSet::<&str>::new();
        for e in &self.entries[start_idx..] {
            if e.translated.is_some() || !seen_texts.insert(e.original.as_str()) {
                continue;
            }
            batch.push(e.clone());
            if batch.len() >= limit {
                break;
            }
        }
        Some(batch)
    }

    pub fn apply_translations(
        &mut self,
        batch: &[CueEntry],
        parsed: &HashMap<usize, String>,
    ) -> usize {
        let mut newly_translated = 0;
        for item in batch {
            let translated_text = parsed
                .get(&item.id)
                .cloned()
                .unwrap_or_else(|| item.original.clone());
            for entry in &mut self.entries {
                if entry.translated.is_some() {
                    continue;
                }
                let is_target = entry.id == item.id;
                let is_nearby_dup =
                    entry.original == item.original && (entry.end_sec - item.end_sec).abs() <= 10.0;
                if is_target || is_nearby_dup {
                    entry.translated = Some(translated_text.clone());
                    newly_translated += 1;
                }
            }
        }
        newly_translated
    }

    pub fn write_to_file(&self, out_path: &Path) -> Result<()> {
        let overrides = self
            .entries
            .iter()
            .filter_map(|e| Some((e.raw_index, e.render_text()?)))
            .collect::<HashMap<usize, String>>();

        let tmp_path = out_path.with_extension("tmp");
        let mut writer = BufWriter::new(File::create(&tmp_path)?);

        for h in &self.header_lines {
            writeln!(writer, "{h}")?;
        }
        for (idx, raw) in self.raw_events.iter().enumerate() {
            if let Some(rendered) = overrides.get(&idx) {
                if let Some(dlg) = split_ass_dialogue(raw) {
                    writeln!(writer, "{}{rendered}", dlg.prefix)?;
                    continue;
                }
            }
            writeln!(writer, "{raw}")?;
        }

        writer.flush()?;
        fs::rename(&tmp_path, out_path)?;
        Ok(())
    }
}
