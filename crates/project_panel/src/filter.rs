use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui::{App, Context, Focusable, InteractiveElement, Pixels, Point, Window};
use menu::{SelectNext, SelectPrevious};
use project::{Entry, WorktreeId};
use regex::{Regex, RegexBuilder};
use ui::{ScrollableHandle, Tooltip, prelude::*};
use workspace::SelectedEntry;
use worktree::Snapshot;

use crate::{
    ClearFilter, ConfirmFilter, FoldedAncestors, ProjectPanel, SelectNextMatch,
    SelectPreviousMatch, ToggleFilter, ToggleFilterCaseSensitive, ToggleFilterFuzzy,
    ToggleFilterRegex, entry_file_name, is_entry_shown,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum FilterMode {
    #[default]
    Substring,
    Fuzzy,
    Regex,
}

#[derive(Clone, Default)]
pub(super) struct Query {
    pub text: String,
    pub mode: FilterMode,
    pub case_sensitive: bool,
}

pub(super) struct Filter {
    pub query: Query,
    pub results: FilterResults,
    pub ordered_matches: Vec<SelectedEntry>,
    pub saved_selection: Option<SelectedEntry>,
    pub saved_scroll: Point<Pixels>,
    pub saved_ancestors: collections::HashMap<project::ProjectEntryId, FoldedAncestors>,
}

#[derive(Clone, Default)]
pub(super) enum FilterResults {
    #[default]
    Pending,
    Invalid(String),
    Ready(Arc<MatchTree>),
}

pub(super) struct MatchTree {
    matcher: Matcher,
    matches: HashSet<SelectedEntry>,
    ancestors: HashSet<SelectedEntry>,
}

impl MatchTree {
    pub fn build(
        query: &Query,
        snapshots: &[(Snapshot, bool)],
        hide_root: bool,
        hide_gitignore: bool,
        hide_hidden: bool,
        canceled: &AtomicBool,
    ) -> Option<FilterResults> {
        let matcher = match Matcher::new(query) {
            Ok(matcher) => matcher,
            Err(error) => return Some(FilterResults::Invalid(error.to_string())),
        };
        let mut tree = Self {
            matcher,
            matches: HashSet::new(),
            ancestors: HashSet::new(),
        };
        for (snapshot, _) in snapshots {
            let mut entries = snapshot.entries(!hide_gitignore, 0);
            while let Some(entry) = entries.entry() {
                if canceled.load(Ordering::Relaxed) {
                    return None;
                }
                if !is_entry_shown(entry, hide_gitignore, hide_hidden) {
                    entries.advance_to_sibling();
                    continue;
                }
                let name = entry_file_name(entry, snapshot.root_name());
                let matches = !(hide_root && entry.path.is_empty())
                    && (tree.matcher.is_match(name)
                        || (tree.matcher.match_path
                            && tree.matcher.is_match(entry.path.as_unix_str())));
                if matches {
                    tree.matches.insert(Self::selection(snapshot.id(), entry));
                    for path in entry.path.ancestors().skip(1) {
                        let Some(ancestor) = snapshot.entry_for_path(path) else {
                            break;
                        };
                        if !tree
                            .ancestors
                            .insert(Self::selection(snapshot.id(), ancestor))
                        {
                            break;
                        }
                    }
                }
                entries.advance();
            }
        }
        Some(FilterResults::Ready(Arc::new(tree)))
    }

    fn selection(worktree_id: WorktreeId, entry: &Entry) -> SelectedEntry {
        SelectedEntry {
            worktree_id,
            entry_id: entry.id,
        }
    }

    pub fn contains(&self, selection: SelectedEntry) -> bool {
        self.matches(selection) || self.has_children(selection)
    }

    pub fn matches(&self, selection: SelectedEntry) -> bool {
        self.matches.contains(&selection)
    }

    pub fn has_children(&self, selection: SelectedEntry) -> bool {
        self.ancestors.contains(&selection)
    }

    pub fn highlights(&self, label: &str, path: &str) -> Vec<usize> {
        if self.matcher.match_path
            && let Some(prefix) = path.strip_suffix(label)
            && self.matcher.is_match(path)
        {
            self.matcher
                .highlights(path)
                .into_iter()
                .filter_map(|offset| offset.checked_sub(prefix.len()))
                .collect()
        } else {
            self.matcher.highlights(label)
        }
    }
}

struct Matcher {
    pattern: Pattern,
    match_path: bool,
}

enum Pattern {
    Regex(Regex),
    Subsequence {
        query: Vec<char>,
        case_sensitive: bool,
    },
}

impl Matcher {
    fn new(query: &Query) -> Result<Self, regex::Error> {
        let normalized = if cfg!(windows) && query.mode != FilterMode::Regex {
            query.text.replace('\\', "/")
        } else {
            query.text.clone()
        };
        let match_path = normalized.contains('/');
        let pattern = match query.mode {
            FilterMode::Fuzzy => Pattern::Subsequence {
                query: normalized.chars().collect(),
                case_sensitive: query.case_sensitive,
            },
            FilterMode::Substring | FilterMode::Regex => {
                let source = if query.mode == FilterMode::Substring {
                    regex::escape(&normalized)
                } else {
                    normalized
                };
                Pattern::Regex(
                    RegexBuilder::new(&source)
                        .case_insensitive(!query.case_sensitive)
                        .size_limit(1 << 20)
                        .build()?,
                )
            }
        };
        Ok(Self {
            pattern,
            match_path,
        })
    }

    fn is_match(&self, text: &str) -> bool {
        match &self.pattern {
            Pattern::Regex(regex) => regex.is_match(text),
            Pattern::Subsequence {
                query,
                case_sensitive,
            } => Self::subsequence(text, query, *case_sensitive, |_| {}),
        }
    }

    fn highlights(&self, label: &str) -> Vec<usize> {
        match &self.pattern {
            Pattern::Regex(regex) => regex
                .find_iter(label)
                .flat_map(|hit| {
                    hit.as_str()
                        .char_indices()
                        .map(move |(offset, _)| hit.start() + offset)
                })
                .collect(),
            Pattern::Subsequence {
                query,
                case_sensitive,
            } => {
                let mut positions = Vec::new();
                if !Self::subsequence(label, query, *case_sensitive, |offset| {
                    positions.push(offset)
                }) {
                    positions.clear();
                }
                positions
            }
        }
    }

    // The tree already defines the order, so fuzzy matching only needs to find
    // an ordered subsequence and its byte positions.
    fn subsequence(
        text: &str,
        query: &[char],
        case_sensitive: bool,
        mut matched: impl FnMut(usize),
    ) -> bool {
        let mut chars = text.char_indices();
        query.iter().all(|&wanted| {
            if let Some((offset, _)) = chars.find(|&(_, actual)| {
                wanted == actual
                    || (!case_sensitive && wanted.to_lowercase().eq(actual.to_lowercase()))
            }) {
                matched(offset);
                true
            } else {
                false
            }
        })
    }
}

impl ProjectPanel {
    pub(super) fn toggle_filter(
        &mut self,
        _: &ToggleFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.filter.is_some() {
            self.clear_filter(&ClearFilter, window, cx);
        } else if self.state.edit_state.is_none() {
            self.context_menu = None;
            self.filter_editor
                .update(cx, |editor, cx| editor.set_text("", window, cx));
            self.filter = Some(Filter {
                query: Default::default(),
                results: FilterResults::Pending,
                ordered_matches: Vec::new(),
                saved_selection: self.selection,
                saved_scroll: self.scroll_handle.offset(),
                saved_ancestors: self.state.ancestors.clone(),
            });
            window.focus(&self.filter_editor.focus_handle(cx), cx);
            cx.notify();
        }
    }

    pub(super) fn invalidate_filter(&mut self) {
        if let Some(filter) = &mut self.filter {
            filter.results = FilterResults::Pending;
        }
    }

    pub(super) fn set_filter_query(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(filter) = &mut self.filter else {
            return;
        };
        if filter.query.text == query {
            return;
        }
        filter.query.text = query;
        filter.results = FilterResults::Pending;
        let is_empty = filter.query.text.is_empty();
        if is_empty {
            self.selection = filter.saved_selection;
            self.state.ancestors.clone_from(&filter.saved_ancestors);
            self.update_visible_entries_task.restore_scroll = Some(filter.saved_scroll);
        } else {
            self.update_visible_entries_task.restore_scroll = None;
        }
        self.update_visible_entries(None, false, !is_empty, window, cx);
        cx.notify();
    }

    pub(super) fn clear_filter(
        &mut self,
        _: &ClearFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((saved_selection, saved_scroll)) = self.finish_filter(window, cx) else {
            return;
        };
        self.selection = saved_selection.filter(|selection| {
            self.project
                .read(cx)
                .worktree_for_id(selection.worktree_id, cx)
                .is_some_and(|worktree| {
                    worktree.read(cx).entry_for_id(selection.entry_id).is_some()
                })
        });
        self.update_visible_entries_task.restore_scroll = Some(saved_scroll);
        self.update_visible_entries(None, false, false, window, cx);
        cx.notify();
    }

    fn finish_filter(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(Option<SelectedEntry>, Point<Pixels>)> {
        let filter = self.filter.take()?;
        self.state.ancestors = filter.saved_ancestors;
        self.filter_editor
            .update(cx, |editor, cx| editor.set_text("", window, cx));
        window.focus(&self.focus_handle, cx);
        Some((filter.saved_selection, filter.saved_scroll))
    }

    pub(super) fn confirm_filter(
        &mut self,
        _: &ConfirmFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(selection) = self.selection {
            self.open_filter_match(selection, window, cx);
        }
    }

    pub(super) fn is_filter_match(&self, selection: SelectedEntry, cx: &App) -> bool {
        self.filter.as_ref().is_some_and(|filter| {
            filter.query.text == self.filter_editor.read(cx).text(cx)
                && (filter.query.text.is_empty()
                    || matches!(&filter.results, FilterResults::Ready(tree) if tree.matches(selection)))
        })
    }

    pub(super) fn open_filter_match(
        &mut self,
        selection: SelectedEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_filter_match(selection, cx) {
            return;
        }
        let Some(worktree) = self
            .project
            .read(cx)
            .worktree_for_id(selection.worktree_id, cx)
        else {
            return;
        };
        let Some(entry) = worktree.read(cx).entry_for_id(selection.entry_id) else {
            return;
        };
        let is_directory = entry.is_dir();
        if self.finish_filter(window, cx).is_none() {
            return;
        }
        self.selection = Some(selection);
        self.update_visible_entries_task.restore_scroll = None;
        self.state
            .expanded_dir_ids
            .entry(selection.worktree_id)
            .or_default();
        if is_directory {
            self.state.unfolded_dir_ids.insert(selection.entry_id);
        }
        self.expand_entry(selection.worktree_id, selection.entry_id, cx);
        self.update_visible_entries(None, false, true, window, cx);
        if !is_directory {
            self.open_entry(selection.entry_id, true, false, cx);
        }
        cx.notify();
    }

    pub(super) fn select_next_match(
        &mut self,
        _: &SelectNextMatch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_filter_match(true, window, cx);
    }

    pub(super) fn select_previous_match(
        &mut self,
        _: &SelectPreviousMatch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_filter_match(false, window, cx);
    }

    fn select_filter_match(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(filter) = &self.filter else {
            return;
        };
        if filter.query.text.is_empty() {
            if forward {
                self.select_next(&SelectNext, window, cx);
            } else {
                self.select_previous(&SelectPrevious, window, cx);
            }
            return;
        }
        if !matches!(filter.results, FilterResults::Ready(_)) || filter.ordered_matches.is_empty() {
            return;
        }
        let count = filter.ordered_matches.len();
        let index = filter
            .ordered_matches
            .iter()
            .position(|entry| Some(*entry) == self.selection);
        let next = match (index, forward) {
            (Some(index), true) => (index + 1) % count,
            (Some(index), false) => (index + count - 1) % count,
            (None, true) => 0,
            (None, false) => count - 1,
        };
        self.selection = filter.ordered_matches.get(next).copied();
        self.autoscroll(cx);
    }

    pub(super) fn toggle_filter_case_sensitive(
        &mut self,
        _: &ToggleFilterCaseSensitive,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(filter) = &mut self.filter {
            filter.query.case_sensitive = !filter.query.case_sensitive;
            self.update_filter_options(window, cx);
        }
    }

    pub(super) fn toggle_filter_regex(
        &mut self,
        _: &ToggleFilterRegex,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_filter_mode(FilterMode::Regex, window, cx);
    }

    pub(super) fn toggle_filter_fuzzy(
        &mut self,
        _: &ToggleFilterFuzzy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_filter_mode(FilterMode::Fuzzy, window, cx);
    }

    fn toggle_filter_mode(
        &mut self,
        mode: FilterMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(filter) = &mut self.filter {
            filter.query.mode = if filter.query.mode == mode {
                FilterMode::Substring
            } else {
                mode
            };
            self.update_filter_options(window, cx);
        }
    }

    fn update_filter_options(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .filter
            .as_ref()
            .is_some_and(|filter| !filter.query.text.is_empty())
        {
            self.invalidate_filter();
            self.update_visible_entries(None, false, false, window, cx);
        }
        window.focus(&self.filter_editor.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn render_filter(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let filter = self.filter.as_ref()?;
        let count = filter.ordered_matches.len();
        let (summary, error) = if filter.query.text.is_empty() {
            (None, None)
        } else {
            match &filter.results {
                FilterResults::Pending => (Some("…".into()), None),
                FilterResults::Invalid(error) => {
                    (Some("Invalid regex".into()), Some(error.clone()))
                }
                FilterResults::Ready(_) if count == 0 => (Some("0".into()), None),
                FilterResults::Ready(_) => {
                    let index = filter
                        .ordered_matches
                        .iter()
                        .position(|entry| Some(*entry) == self.selection);
                    let summary = index.map_or_else(
                        || count.to_string(),
                        |index| format!("{}/{count}", index + 1),
                    );
                    (Some(summary), None)
                }
            }
        };
        Some(
            h_flex()
                .id("project-panel-filter")
                .w_full()
                .flex_shrink_0()
                .gap_1()
                .px_1()
                .py_0p5()
                .border_b_1()
                .border_color(cx.theme().colors().border)
                .child(div().flex_1().min_w_0().child(self.filter_editor.clone()))
                .when_some(summary, |bar, summary| {
                    bar.child(
                        div()
                            .id("project-panel-filter-status")
                            .when_some(error.clone(), |status, error| {
                                status.tooltip(Tooltip::text(error))
                            })
                            .child(Label::new(summary).size(LabelSize::XSmall).color(
                                if error.is_some() {
                                    Color::Error
                                } else {
                                    Color::Muted
                                },
                            )),
                    )
                })
                .child(
                    IconButton::new("project-panel-filter-case", IconName::CaseSensitive)
                        .icon_size(IconSize::Small)
                        .toggle_state(filter.query.case_sensitive)
                        .tooltip(Tooltip::text("Match Case"))
                        .on_click(cx.listener(|panel, _, window, cx| {
                            panel.toggle_filter_case_sensitive(
                                &ToggleFilterCaseSensitive,
                                window,
                                cx,
                            )
                        })),
                )
                .child(
                    IconButton::new("project-panel-filter-fuzzy", IconName::FolderSearch)
                        .icon_size(IconSize::Small)
                        .toggle_state(filter.query.mode == FilterMode::Fuzzy)
                        .tooltip(Tooltip::text("Fuzzy Match"))
                        .on_click(cx.listener(|panel, _, window, cx| {
                            panel.toggle_filter_fuzzy(&ToggleFilterFuzzy, window, cx)
                        })),
                )
                .child(
                    IconButton::new("project-panel-filter-regex", IconName::Regex)
                        .icon_size(IconSize::Small)
                        .toggle_state(filter.query.mode == FilterMode::Regex)
                        .tooltip(Tooltip::text("Use Regular Expressions"))
                        .on_click(cx.listener(|panel, _, window, cx| {
                            panel.toggle_filter_regex(&ToggleFilterRegex, window, cx)
                        })),
                )
                .child(
                    IconButton::new("project-panel-filter-close", IconName::Close)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("Close Filter"))
                        .on_click(cx.listener(|panel, _, window, cx| {
                            panel.clear_filter(&ClearFilter, window, cx)
                        })),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_filter_matching_modes_and_highlights() {
        let matcher = |text: &str, mode, case_sensitive| {
            Matcher::new(&Query {
                text: text.into(),
                mode,
                case_sensitive,
            })
        };
        let substring = matcher("TÉN", FilterMode::Substring, false).unwrap();
        assert!(substring.is_match("ténse.rs"));
        assert_eq!(substring.highlights("🎛ténse.rs"), vec![4, 5, 7]);
        assert!(
            !matcher("TÉN", FilterMode::Substring, true)
                .unwrap()
                .is_match("ténse.rs")
        );
        assert!(
            matcher(".cpp", FilterMode::Substring, false)
                .unwrap()
                .is_match("main.cpp")
        );
        assert!(
            !matcher(".cpp", FilterMode::Substring, false)
                .unwrap()
                .is_match("mainXcpp")
        );
        assert_eq!(
            matcher("tnsr", FilterMode::Fuzzy, false)
                .unwrap()
                .highlights("Tensor.rs"),
            vec![0, 2, 3, 5]
        );
        assert!(
            !matcher("Tnsr", FilterMode::Fuzzy, true)
                .unwrap()
                .is_match("tensor.rs")
        );
        let regex = matcher(r".*test.*\.rs$", FilterMode::Regex, false).unwrap();
        assert!(regex.is_match("unit_Test.rs"));
        assert!(!regex.is_match("unit_test.cpp"));
        assert!(matcher("[", FilterMode::Regex, false).is_err());
        let path = matcher("worker/src/tensor", FilterMode::Substring, false).unwrap();
        assert!(path.match_path);
        assert!(path.is_match("crates/worker/src/tensor_cache.rs"));
        assert!(!path.is_match("crates/core/src/tensor.rs"));
    }
}
