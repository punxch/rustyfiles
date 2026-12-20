//! The file listing determines the layout. Shell properties only fill in values.
use super::{Category, Entry, Path, PathBuf, PreviewText, SharedString, icons, item_property_rows, media_value_is_machine_graph};
use std::collections::VecDeque;
use std::rc::Rc;

type Fact = (&'static str, String);
const VIDEO_FIELDS: [&str; 8] = [
    "Süre", "Çözünürlük", "Kare hızı", "Video bit hızı", "Toplam bit hızı", "Ses bit hızı", "Örnekleme", "Kanal",
];
fn fields(entry: &Entry) -> &'static [&'static str] {
    match icons::category(entry) {
        Category::Video => &VIDEO_FIELDS,
        Category::Audio => &["Süre", "Ses bit hızı", "Örnekleme", "Kanal"],
        Category::Image => &["Boyutlar", "Bit derinliği"],
        Category::Pdf => &["Sayfa"],
        _ => &[],
    }
}
const MAX_FILES: usize = 128;
const MAX_BYTES_PER_FILE: usize = 32 * 1024;
type Highlights = std::sync::Arc<crate::look::viewers::text::Spans>;
pub(super) type TextHead = (PreviewText, Option<Highlights>);

fn reusable(entry: &Entry) -> bool {
    entry.modified_ms != 0 && !entry.is_symlink() && !entry.is_cloud_placeholder()
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct Revision {
    size: u64,
    modified: i64,
    created: i64,
    attrs: u32,
}

impl Revision {
    pub(super) fn of(entry: &Entry) -> Self {
        Self { size: entry.size, modified: entry.modified_ms, created: entry.created_ms, attrs: entry.attrs }
    }
}

#[derive(Clone)]
pub(super) struct Rows {
    pub(super) lines: Rc<[(&'static str, SharedString)]>,
    pub(super) layout_count: usize,
}

impl Rows {
    pub(super) fn new(rows: Vec<Fact>) -> Self {
        let layout_count = rows.len();
        let lines = rows.into_iter().map(|(label, value)| (label, SharedString::from(value))).collect();
        Self { lines, layout_count }
    }

    fn media(path: &Path, entry: &Entry, facts: &[Fact]) -> Self {
        let slots = fields(entry);
        let mut rows = item_property_rows(path, entry, None, &[]);
        for &label in slots {
            let value = facts.iter().find(|(k, _)| *k == label).map_or("—", |(_, v)| v.as_str());
            rows.push((crate::i18n::t(label), value.to_owned()));
        }
        let layout_count = rows.len();
        // Optional tags can wrap. Append them after the stable fields so their
        // arrival cannot move the dates or rebalance the bottom pane's columns.
        for (key, value) in facts {
            if !slots.contains(key) && !media_value_is_machine_graph(value) {
                rows.push((crate::i18n::t(key), value.clone()));
            }
        }
        Self { layout_count, ..Self::new(rows) }
    }
}

#[derive(Default)]
pub(super) struct Details {
    current: Option<Rows>,
    recent: VecDeque<(PathBuf, Revision, Vec<Fact>)>,
    text: VecDeque<(PathBuf, Revision, bool, TextHead)>,
}

impl Details {
    pub(super) fn reset(&mut self) { self.current = None; }

    pub(super) fn rows(&self) -> Option<Rows> { self.current.clone() }

    pub(super) fn text(&mut self, path: &Path, entry: &Entry, dark: bool) -> Option<TextHead> {
        let rev = Revision::of(entry);
        let i = self.text.iter().position(|(p, r, theme, _)| p == path && *r == rev && *theme == dark)?;
        let record = self.text.remove(i)?;
        let head = record.3.clone();
        self.text.push_front(record);
        Some(head)
    }

    pub(super) fn remember_text(&mut self, path: &Path, entry: &Entry, dark: bool, head: &TextHead) {
        if !reusable(entry) || matches!(&head.0, PreviewText::Plain(t) if t.len() > super::TEXT_LIMIT) { return; }
        if head.1.as_ref().is_some_and(|s| s.iter().map(Vec::len).sum::<usize>() > 4096) { return; }
        self.text.retain(|(p, _, _, _)| p != path);
        self.text.truncate(15);
        self.text.push_front((path.to_owned(), Revision::of(entry), dark, head.clone()));
    }

    pub(super) fn select(&mut self, path: &Path, entry: &Entry) -> Option<Vec<Fact>> {
        let revision = Revision::of(entry);
        let index = self.recent.iter().position(|(p, stamp, _)| p == path && *stamp == revision);
        let hit = index.and_then(|i| self.recent.remove(i)).map(|record| {
            let facts = record.2.clone();
            self.recent.push_front(record);
            facts
        });
        self.current = Some(Rows::media(path, entry, hit.as_deref().unwrap_or_default()));
        hit
    }

    pub(super) fn fill(&mut self, path: &Path, entry: &Entry, facts: &[Fact]) {
        self.current = Some(Rows::media(path, entry, facts));
        self.recent.retain(|(p, _, _)| p != path);
        if !reusable(entry) || facts.is_empty()
            || facts.iter().map(|(_, value)| value.len()).sum::<usize>() > MAX_BYTES_PER_FILE { return; }
        self.recent.truncate(MAX_FILES - 1);
        self.recent.push_front((path.to_owned(), Revision::of(entry), facts.to_vec()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rf_core::{EntryKind, attrs, previewpane::property_plan};

    fn video() -> Entry {
        Entry::new("sample.mp4", EntryKind::File, 65536, 1234, 1230, 0)
    }

    #[test]
    fn file_details_keep_the_same_leading_rows_when_switching_types() {
        let mut details = Details::default();
        let common = Rows::new(item_property_rows(Path::new("sample.mp4"), &video(), None, &[]));
        let common_keys = |r: &Rows| r.lines.iter().take(5).map(|(k, _)| *k).collect::<Vec<_>>();
        for (name, key) in [
            ("clip.mp4", "Çözünürlük"), ("cover.png", "Boyutlar"), ("song.m4a", "Örnekleme"),
            ("manual.pdf", "Sayfa"), ("report.docx", "Yazar"), ("data.xlsx", "Başlık"),
        ] {
            let path = Path::new(name);
            let e = Entry::new(name, EntryKind::File, 65536, 1234, 1230, 0);
            assert!(details.select(path, &e).is_none());
            let pending = details.rows().unwrap();
            assert_eq!(common_keys(&pending), common_keys(&common), "{name}");
            let facts = vec![(key, name.to_string()), ("Yorumlar", "optional".to_owned())];
            details.fill(path, &e, &facts);
            let ready = details.rows().unwrap();
            assert_eq!(pending.layout_count, ready.layout_count);
            assert_eq!(&pending.lines[..5], &ready.lines[..5]);
            assert!(ready.lines.iter().any(|(_, value)| value.as_str() == name));
            assert_eq!(details.select(path, &e).unwrap(), facts);
        }
    }

    #[test]
    fn text_previews_are_bound_to_the_file_revision_and_theme() {
        let mut details = Details::default();
        let path = Path::new("notes.md");
        let e = Entry::new("notes.md", EntryKind::File, 42, 987, 80, 0);
        let old = PreviewText::Markdown(crate::look::viewers::markdown::parse("# Old content"));
        details.remember_text(path, &e, true, &(old, None));
        assert!(matches!(details.text(path, &e, true), Some((PreviewText::Markdown(_), None))));
        assert!(details.text(path, &e, false).is_none());
        assert!(details.text(Path::new("other.md"), &e, true).is_none());
        let updated = Entry { modified_ms: 988, ..e };
        assert!(details.text(path, &updated, true).is_none());
        details.remember_text(path, &updated, true, &(PreviewText::Plain("New content".into()), None));
        assert!(matches!(details.text(path, &updated, true), Some((PreviewText::Plain(t), None)) if t.as_str() == "New content"));
    }

    #[test]
    fn video_details_keep_dates_and_columns_fixed_with_or_without_audio() {
        let path = Path::new(r"C:\sample.mp4");
        let entry = video();
        let pending = Rows::media(path, &entry, &[]);
        let labels = |rows: &Rows| rows.lines[..rows.layout_count].iter().map(|(k, _)| *k).collect::<Vec<_>>();
        let expected = labels(&pending);
        let full = VIDEO_FIELDS.iter().map(|&k| (k, format!("value for {k}"))).collect::<Vec<_>>();
        let with_title = [("Süre", "00:01".to_owned()), ("Başlık", "Clip".to_owned())];
        for facts in [&full[..], &full[..5], &with_title[..]] {
            let ready = Rows::media(path, &entry, facts);
            assert_eq!(labels(&ready), expected);
            assert_eq!(ready.lines[5].1.as_str(), facts[0].1);
            for (w, h) in [(240., 160.), (600., 185.), (1050., 120.)] {
                assert_eq!(property_plan(w, h, pending.layout_count).columns, property_plan(w, h, ready.layout_count).columns);
            }
        }
        let tagged = Rows::media(path, &entry, &with_title);
        assert_eq!(tagged.lines.last().unwrap().1.as_str(), "Clip");
        assert_eq!(tagged.lines[6].1.as_str(), "—");
    }

    #[test]
    fn video_details_hit_only_the_same_file_revision_and_never_display_the_previous_values() {
        let mut details = Details::default();
        let a = Path::new(r"C:\a\sample.mp4");
        let b = Path::new(r"C:\b\sample.mp4");
        let entry = video();
        let props = vec![("Süre", "00:02:30".to_owned()), ("Çözünürlük", "1920 × 1080".to_owned())];
        assert!(details.select(a, &entry).is_none());
        details.fill(a, &entry, &props);
        details.reset();
        assert!(details.rows().is_none());
        assert!(details.select(b, &entry).is_none());
        assert!(!details.rows().unwrap().lines.iter().any(|(_, v)| v.as_str() == "00:02:30"));
        assert_eq!(details.select(a, &entry).as_ref(), Some(&props));
        let ready = details.rows().unwrap();
        assert_eq!(ready.lines[6].1.as_str(), "1920 × 1080");
        assert!(Rc::ptr_eq(&ready.lines, &details.rows().unwrap().lines));
        for changed in [
            Entry { modified_ms: 999, ..video() }, Entry { created_ms: 999, ..video() },
            Entry { size: 1, ..video() }, Entry { attrs: attrs::OFFLINE, ..video() },
        ] {
            assert!(details.select(a, &changed).is_none());
        }
    }

    #[test]
    fn video_details_cache_is_bounded_and_does_not_cache_missing_or_oversized_results() {
        let mut details = Details::default();
        let entry = video();
        let path = Path::new("test.mp4");
        for facts in [Vec::new(), vec![("Başlık", "A".repeat(MAX_BYTES_PER_FILE + 1))]] {
            details.fill(path, &entry, &facts);
            assert!(details.select(path, &entry).is_none());
        }
        let props = [("Süre", "00:00:01".to_owned())];
        for i in 0..MAX_FILES {
            details.fill(Path::new(&format!("{i}.mp4")), &entry, &props);
        }
        assert!(details.select(Path::new("0.mp4"), &entry).is_some());
        details.fill(path, &entry, &props);
        assert!(details.select(Path::new("1.mp4"), &entry).is_none());
        assert!(details.select(Path::new("0.mp4"), &entry).is_some());
    }
}
