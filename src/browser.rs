//! UI-independent browser state: navigation history and the listing view
//! (filter, sort, selection). No egui types here so any front end can drive it.

use std::collections::HashSet;

use crate::config::BucketDef;
use crate::s3::{Entry, human_size};

// ----------------------------------------------------------------------------- locations

/// Parse `s3://bucket/prefix` (or `bucket/prefix`) from the command line.
pub fn parse_location(arg: &str) -> Option<(String, String)> {
    let rest = arg.strip_prefix("s3://").unwrap_or(arg);
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    (!bucket.is_empty()).then(|| (bucket.to_string(), prefix.to_string()))
}

/// Parent of a folder prefix (`a/b/` -> `a/`, `a/` -> ``). `None` at the bucket root.
pub fn parent_prefix(prefix: &str) -> Option<String> {
    if prefix.is_empty() {
        return None;
    }
    let p = prefix.strip_suffix('/').unwrap_or(prefix);
    Some(p.rfind('/').map(|i| p[..=i].to_string()).unwrap_or_default())
}

/// Decide the bucket list and starting location after connecting.
///
/// Listing buckets is often not permitted, so the connection's predefined buckets, its
/// default bucket and a command-line location are merged into the listed ones. Predefined
/// buckets come first in their configured order (keeping their alias and description),
/// the rest follow sorted by name. A command-line location wins over the default bucket,
/// which wins over the first predefined bucket, then the first listed one. Returns
/// `(bucket list, start bucket, start prefix)`; the start bucket may be empty.
pub fn initial_location(
    listed: Vec<String>,
    predefined: &[BucketDef],
    default_bucket: &str,
    start_at: Option<(String, String)>,
) -> (Vec<BucketDef>, String, String) {
    let default = default_bucket.trim().to_string();
    let (start, prefix) = start_at.unwrap_or_else(|| {
        let b = if !default.is_empty() {
            default.clone()
        } else {
            predefined.first().map(|b| b.name.clone()).or_else(|| listed.first().cloned()).unwrap_or_default()
        };
        (b, String::new())
    });
    let mut list: Vec<BucketDef> = Vec::new();
    for b in predefined.iter().filter(|b| !b.name.is_empty()) {
        if !list.iter().any(|o| o.name == b.name) {
            list.push(b.clone());
        }
    }
    let fixed = list.len();
    for name in listed.into_iter().chain([default, start.clone()]) {
        if !name.is_empty() && !list.iter().any(|o| o.name == name) {
            list.push(BucketDef::named(name));
        }
    }
    list[fixed..].sort_by(|a, b| a.name.cmp(&b.name));
    (list, start, prefix)
}

// ----------------------------------------------------------------------------- navigation

/// Current location plus back/forward history.
#[derive(Default)]
pub struct Nav {
    pub bucket: String,
    pub prefix: String,
    back: Vec<(String, String)>,
    forward: Vec<(String, String)>,
}

impl Nav {
    pub fn can_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    pub fn can_up(&self) -> bool {
        !self.prefix.is_empty()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Jump to a location without touching history (initial location after connecting).
    pub fn reset_to(&mut self, bucket: String, prefix: String) {
        self.clear();
        self.bucket = bucket;
        self.prefix = prefix;
    }

    /// Go to a location, recording history. Returns false (and does nothing) for an
    /// empty bucket. Going to the current location is allowed: it acts as a reload.
    pub fn go(&mut self, bucket: String, prefix: String) -> bool {
        if bucket.is_empty() {
            return false;
        }
        if (&bucket, &prefix) != (&self.bucket, &self.prefix) {
            self.back.push((std::mem::take(&mut self.bucket), std::mem::take(&mut self.prefix)));
            self.forward.clear();
        }
        self.bucket = bucket;
        self.prefix = prefix;
        true
    }

    pub fn back(&mut self) -> bool {
        let Some(loc) = self.back.pop() else { return false };
        self.forward.push((std::mem::take(&mut self.bucket), std::mem::take(&mut self.prefix)));
        (self.bucket, self.prefix) = loc;
        true
    }

    pub fn forward(&mut self) -> bool {
        let Some(loc) = self.forward.pop() else { return false };
        self.back.push((std::mem::take(&mut self.bucket), std::mem::take(&mut self.prefix)));
        (self.bucket, self.prefix) = loc;
        true
    }

    pub fn up(&mut self) -> bool {
        match parent_prefix(&self.prefix) {
            Some(parent) => self.go(self.bucket.clone(), parent),
            None => false,
        }
    }

    pub fn s3_url(&self) -> String {
        format!("s3://{}/{}", self.bucket, self.prefix)
    }
}

// ----------------------------------------------------------------------------- listing

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortCol {
    Name,
    Size,
    Modified,
    Kind,
}

/// Modifier state of a row click, in front-end-neutral form.
#[derive(Clone, Copy, Default)]
pub struct Click {
    /// Ctrl (Cmd on macOS): toggle one row
    pub toggle: bool,
    /// Shift: select the range from the anchor
    pub range: bool,
}

/// Entries of the current folder with the filtered/sorted view and the selection.
///
/// `view` holds indices into `entries` in display order and is rebuilt lazily, so
/// row indices passed in are positions in the view and are bounds-checked.
/// Selection and the range anchor are stored as keys so they survive re-sorting.
pub struct Listing {
    entries: Vec<Entry>,
    view: Vec<usize>,
    dirty: bool,
    selected: HashSet<String>,
    anchor: Option<String>,
    filter: String,
    sort: SortCol,
    sort_desc: bool,
}

impl Default for Listing {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            view: Vec::new(),
            dirty: false,
            selected: HashSet::new(),
            anchor: None,
            filter: String::new(),
            sort: SortCol::Name,
            sort_desc: false,
        }
    }
}

impl Listing {
    /// Drop entries and selection (new folder). Filter and sort are kept.
    pub fn clear_entries(&mut self) {
        self.entries.clear();
        self.view.clear();
        self.selected.clear();
        self.anchor = None;
        self.dirty = true;
    }

    /// Drop everything including the filter (disconnect).
    pub fn reset(&mut self) {
        self.clear_entries();
        self.filter.clear();
    }

    pub fn extend(&mut self, entries: Vec<Entry>) {
        self.entries.extend(entries);
        self.dirty = true;
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    // ---- filter / sort

    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Mutable access for text-edit widgets; call `filter_changed` after an edit.
    pub fn filter_mut(&mut self) -> &mut String {
        &mut self.filter
    }

    pub fn filter_changed(&mut self) {
        self.dirty = true;
    }

    pub fn set_filter(&mut self, f: impl Into<String>) {
        self.filter = f.into();
        self.dirty = true;
    }

    pub fn sort(&self) -> (SortCol, bool) {
        (self.sort, self.sort_desc)
    }

    /// Header click: sort by `col`, toggling direction if it is already the sort column.
    pub fn sort_by(&mut self, col: SortCol) {
        self.sort_desc = self.sort == col && !self.sort_desc;
        self.sort = col;
        self.dirty = true;
    }

    /// Rebuild the view if entries, filter or sort changed. Call once before drawing.
    pub fn refresh_view(&mut self) {
        if !self.dirty {
            return;
        }
        let flt = self.filter.trim().to_lowercase();
        let mut view: Vec<usize> = (0..self.entries.len())
            .filter(|&i| flt.is_empty() || self.entries[i].name.to_lowercase().contains(&flt))
            .collect();
        let (col, desc, entries) = (self.sort, self.sort_desc, &self.entries);
        view.sort_by(|&a, &b| {
            let (a, b) = (&entries[a], &entries[b]);
            // folders always first
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                let o = match col {
                    SortCol::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                    SortCol::Size => a.size.cmp(&b.size),
                    SortCol::Modified => a.modified.cmp(&b.modified),
                    SortCol::Kind => a.kind.to_lowercase().cmp(&b.kind.to_lowercase()),
                };
                if desc { o.reverse() } else { o }
            })
        });
        self.view = view;
        self.dirty = false;
    }

    // ---- view

    pub fn view_len(&self) -> usize {
        self.view.len()
    }

    /// Entry at a view row. Bounds-checked: `view` is rebuilt lazily, so never index blindly.
    pub fn row(&self, i: usize) -> Option<&Entry> {
        self.view.get(i).and_then(|&v| self.entries.get(v))
    }

    /// Entries in display order.
    pub fn view_entries(&self) -> impl Iterator<Item = &Entry> {
        self.view.iter().filter_map(|&i| self.entries.get(i))
    }

    // ---- selection

    pub fn has_selection(&self) -> bool {
        !self.selected.is_empty()
    }

    pub fn is_selected(&self, e: &Entry) -> bool {
        self.selected.contains(&e.key)
    }

    /// Selected entries that are visible, in display order.
    pub fn selected_entries(&self) -> Vec<Entry> {
        self.view_entries().filter(|e| self.selected.contains(&e.key)).cloned().collect()
    }

    pub fn select_all(&mut self) {
        self.selected = self.view_entries().map(|e| e.key.clone()).collect();
    }

    /// Select exactly one view row and make it the anchor.
    pub fn select_only(&mut self, i: usize) {
        if let Some(k) = self.row(i).map(|e| e.key.clone()) {
            self.selected = HashSet::from([k.clone()]);
            self.anchor = Some(k);
        }
    }

    /// Left click on a view row with the given modifiers.
    pub fn click(&mut self, i: usize, m: Click) {
        let Some(k) = self.row(i).map(|e| e.key.clone()) else { return };
        let anchor_idx = self.anchor.as_ref().and_then(|a| self.view_entries().position(|e| &e.key == a));
        if m.toggle {
            if !self.selected.remove(&k) {
                self.selected.insert(k.clone());
            }
            self.anchor = Some(k);
        } else if let (true, Some(a)) = (m.range, anchor_idx) {
            let (lo, hi) = (a.min(i), a.max(i));
            self.selected = (lo..=hi).filter_map(|j| self.row(j).map(|e| e.key.clone())).collect();
        } else {
            self.selected = HashSet::from([k.clone()]);
            self.anchor = Some(k);
        }
    }

    /// Right click: keep a selection that already contains the row, otherwise select only it.
    pub fn context_click(&mut self, i: usize) {
        if let Some(e) = self.row(i)
            && !self.selected.contains(&e.key)
        {
            self.select_only(i);
        }
    }

    // ---- derived info

    /// Names in this folder that also appear in `names` (overwrite check).
    pub fn clashes(&self, names: &[String]) -> Vec<String> {
        names.iter().filter(|n| self.entries.iter().any(|e| &e.name == *n)).cloned().collect()
    }

    /// Status-bar summary: folder/file counts, total size and selection.
    pub fn summary(&self) -> String {
        let dirs = self.entries.iter().filter(|e| e.is_dir).count();
        let files = self.entries.len() - dirs;
        let total: u64 = self.entries.iter().map(|e| e.size).sum();
        let mut s = format!("{dirs} folders, {files} files ({})", human_size(total));
        let sel = self.selected_entries();
        if !sel.is_empty() {
            s += &format!("  |  {} selected ({})", sel.len(), human_size(sel.iter().map(|e| e.size).sum()));
        }
        s
    }
}

// ----------------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, size: u64, modified: i64, kind: &str) -> Entry {
        Entry { is_dir: false, key: format!("p/{name}"), name: name.into(), size, modified: Some(modified), kind: kind.into() }
    }

    fn dir(name: &str) -> Entry {
        Entry { is_dir: true, key: format!("p/{name}/"), name: name.into(), size: 0, modified: None, kind: "Folder".into() }
    }

    fn listing() -> Listing {
        let mut l = Listing::default();
        l.extend(vec![
            file("b.txt", 30, 3, "TXT"),
            dir("zeta"),
            file("A.csv", 10, 2, "CSV"),
            dir("Alpha"),
            file("c.log", 20, 1, "LOG"),
        ]);
        l.refresh_view();
        l
    }

    fn names(l: &Listing) -> Vec<&str> {
        l.view_entries().map(|e| e.name.as_str()).collect()
    }

    fn selected(l: &Listing) -> Vec<String> {
        l.selected_entries().into_iter().map(|e| e.name).collect()
    }

    #[test]
    fn parses_locations() {
        assert_eq!(parse_location("s3://bkt/a/b/"), Some(("bkt".into(), "a/b/".into())));
        assert_eq!(parse_location("bkt"), Some(("bkt".into(), "".into())));
        assert_eq!(parse_location("s3://"), None);
        assert_eq!(parse_location("/x"), None);
    }

    #[test]
    fn parent_prefixes() {
        assert_eq!(parent_prefix(""), None);
        assert_eq!(parent_prefix("a/"), Some("".into()));
        assert_eq!(parent_prefix("a/b/"), Some("a/".into()));
        assert_eq!(parent_prefix("a/b"), Some("a/".into()));
    }

    #[test]
    fn initial_location_prefers_cli_then_default_then_first() {
        let names = |l: &[BucketDef]| l.iter().map(|b| b.name.clone()).collect::<Vec<_>>();
        let list = vec!["z".to_string(), "m".to_string()];
        let (l, b, p) = initial_location(list.clone(), &[], " dflt ", Some(("cli".into(), "x/".into())));
        assert_eq!((names(&l), b.as_str(), p.as_str()), (vec!["cli".into(), "dflt".into(), "m".into(), "z".into()], "cli", "x/"));

        let (l, b, _) = initial_location(list.clone(), &[], "dflt", None);
        assert_eq!((l.len(), b.as_str()), (3, "dflt"));

        let (_, b, _) = initial_location(list.clone(), &[], "", None);
        assert_eq!(b, "z"); // first as listed, before sorting

        let (l, b, _) = initial_location(vec![], &[], "", None);
        assert!(l.is_empty() && b.is_empty());

        // predefined buckets lead in their own order, keep their alias, and are not duplicated
        let pre = vec![
            BucketDef { name: "z".into(), alias: "Zed".into(), description: "last".into() },
            BucketDef::named("b"),
        ];
        let (l, b, _) = initial_location(list, &pre, "", None);
        assert_eq!((names(&l), b.as_str()), (vec!["z".into(), "b".into(), "m".into()], "z"));
        assert_eq!(l[0].label(), "Zed");
        assert_eq!(l[2].label(), "m");
    }

    #[test]
    fn nav_history() {
        let mut n = Nav::default();
        assert!(!n.go(String::new(), "x/".into()));
        n.reset_to("b".into(), "".into());
        assert!(!n.can_back() && !n.can_up());

        assert!(n.go("b".into(), "a/".into()));
        assert!(n.go("b".into(), "a/c/".into()));
        assert!(n.go("b".into(), "a/c/".into())); // reload: no history entry
        assert!(n.back());
        assert_eq!(n.prefix, "a/");
        assert!(n.back());
        assert_eq!(n.prefix, "");
        assert!(!n.back());
        assert!(n.forward());
        assert_eq!(n.prefix, "a/");

        // navigating clears forward history
        assert!(n.go("b".into(), "other/".into()));
        assert!(!n.can_forward());

        assert!(n.up());
        assert_eq!(n.prefix, "");
        assert!(!n.up());
        assert_eq!(n.s3_url(), "s3://b/");
    }

    #[test]
    fn sorts_folders_first_case_insensitive() {
        let mut l = listing();
        assert_eq!(names(&l), ["Alpha", "zeta", "A.csv", "b.txt", "c.log"]);

        l.sort_by(SortCol::Name); // same column toggles direction
        l.refresh_view();
        assert_eq!(names(&l), ["zeta", "Alpha", "c.log", "b.txt", "A.csv"]);

        l.sort_by(SortCol::Size); // new column starts ascending
        l.refresh_view();
        assert_eq!(l.sort(), (SortCol::Size, false));
        assert_eq!(&names(&l)[2..], ["A.csv", "c.log", "b.txt"]);

        l.sort_by(SortCol::Modified);
        l.refresh_view();
        assert_eq!(&names(&l)[2..], ["c.log", "A.csv", "b.txt"]);
    }

    #[test]
    fn filters_by_name() {
        let mut l = listing();
        l.set_filter(" A ");
        l.refresh_view();
        assert_eq!(names(&l), ["Alpha", "zeta", "A.csv"]);
        l.set_filter("nothing");
        l.refresh_view();
        assert_eq!(l.view_len(), 0);
        assert!(l.row(0).is_none());
    }

    #[test]
    fn click_selection() {
        let mut l = listing();
        l.click(2, Click::default());
        assert_eq!(selected(&l), ["A.csv"]);

        l.click(4, Click { range: true, ..Default::default() });
        assert_eq!(selected(&l), ["A.csv", "b.txt", "c.log"]);

        // range is recomputed from the anchor, not extended
        l.click(0, Click { range: true, ..Default::default() });
        assert_eq!(selected(&l), ["Alpha", "zeta", "A.csv"]);

        l.click(1, Click { toggle: true, ..Default::default() });
        assert_eq!(selected(&l), ["Alpha", "A.csv"]);

        // out of range row is ignored
        l.click(99, Click::default());
        assert_eq!(selected(&l), ["Alpha", "A.csv"]);
    }

    #[test]
    fn anchor_survives_resort() {
        let mut l = listing();
        l.click(2, Click::default()); // A.csv
        l.sort_by(SortCol::Name);
        l.refresh_view(); // A.csv is now last (row 4)
        l.click(3, Click { range: true, ..Default::default() });
        assert_eq!(selected(&l), ["b.txt", "A.csv"]);
    }

    #[test]
    fn shift_click_without_anchor_selects_one() {
        let mut l = listing();
        l.click(3, Click { range: true, ..Default::default() });
        assert_eq!(selected(&l), ["b.txt"]);
    }

    #[test]
    fn context_click_keeps_existing_selection() {
        let mut l = listing();
        l.select_all();
        l.context_click(1);
        assert_eq!(l.selected_entries().len(), 5);
        l.click(0, Click::default());
        l.context_click(3);
        assert_eq!(selected(&l), ["b.txt"]);
    }

    #[test]
    fn select_all_only_visible() {
        let mut l = listing();
        l.set_filter(".txt");
        l.refresh_view();
        l.select_all();
        assert_eq!(selected(&l), ["b.txt"]);
    }

    #[test]
    fn clashes_and_summary() {
        let mut l = listing();
        assert_eq!(l.clashes(&["b.txt".into(), "new".into(), "zeta".into()]), ["b.txt", "zeta"]);
        l.click(2, Click::default());
        assert_eq!(l.summary(), format!("2 folders, 3 files ({})  |  1 selected ({})", human_size(60), human_size(10)));
    }

    #[test]
    fn clear_keeps_filter_reset_drops_it() {
        let mut l = listing();
        l.set_filter("a");
        l.select_all();
        l.clear_entries();
        assert_eq!((l.len(), l.has_selection(), l.filter()), (0, false, "a"));
        l.reset();
        assert_eq!(l.filter(), "");
    }
}
