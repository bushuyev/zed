use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Sides {
    pub base: Option<String>,
    pub ours: Option<String>,
    pub theirs: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MarkerRegion {
    pub whole: Range<usize>,
    pub ours: Range<usize>,
    pub theirs: Range<usize>,
}

#[derive(Default)]
pub(super) struct Markers {
    pub regions: Vec<MarkerRegion>,
    pub incomplete: bool,
}

pub(super) fn markers(text: &str) -> Markers {
    let mut result = Markers::default();
    let mut opening = None;
    let mut base_start = None;
    let mut separator = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let line = line.trim_end_matches(['\r', '\n']);
        let Some(kind) = line.as_bytes().first().copied() else {
            continue;
        };
        if !matches!(kind, b'<' | b'|' | b'=' | b'>') {
            continue;
        }
        let width = line
            .as_bytes()
            .iter()
            .take_while(|&&byte| byte == kind)
            .count();
        if width < 3 || !line[width..].is_empty() && !line[width..].starts_with(' ') {
            continue;
        }
        if kind == b'<' && width >= 7 {
            result.incomplete |= opening.is_some();
            opening = Some((width, start, offset));
            base_start = None;
            separator = None;
        } else if let Some((expected_width, begin, ours_start)) = opening
            && expected_width == width
        {
            match kind {
                b'|' if base_start.is_none() && separator.is_none() => base_start = Some(start),
                b'=' if separator.is_none() => separator = Some((start, offset)),
                b'>' if let Some((ours_end, theirs_start)) = separator => {
                    result.regions.push(MarkerRegion {
                        whole: begin..offset,
                        ours: ours_start..base_start.unwrap_or(ours_end),
                        theirs: theirs_start..start,
                    });
                    opening = None;
                }
                _ => {}
            }
        } else if kind == b'>' && width >= 7 && line[width..].starts_with(' ') {
            result.incomplete = true;
        }
    }
    result.incomplete |= opening.is_some();
    result
}

pub(super) fn normalized(text: &str) -> String {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .replace("\r\n", "\n")
}

#[derive(Clone, Debug)]
pub(super) struct DiffRange {
    pub source: Range<usize>,
    pub target: Range<usize>,
}

fn line_offsets(text: &str) -> Vec<usize> {
    let mut offset = 0;
    std::iter::once(0)
        .chain(text.split_inclusive('\n').map(|line| {
            offset += line.len();
            offset
        }))
        .collect()
}

fn line_ranges(source: &str, target: &str) -> Vec<DiffRange> {
    let source_offsets = line_offsets(source);
    let target_offsets = line_offsets(target);
    language::line_diff(source, target)
        .into_iter()
        .filter_map(|(source, target)| {
            Some(DiffRange {
                source: *source_offsets.get(source.start as usize)?
                    ..*source_offsets.get(source.end as usize)?,
                target: *target_offsets.get(target.start as usize)?
                    ..*target_offsets.get(target.end as usize)?,
            })
        })
        .collect()
}

fn translate(diff: &[DiffRange], boundary: usize, after_insertion: bool) -> Option<usize> {
    let mut shift = 0isize;
    for hunk in diff {
        if boundary < hunk.source.start {
            break;
        }
        if boundary == hunk.source.start {
            return Some(if hunk.source.is_empty() && after_insertion {
                hunk.target.end
            } else {
                hunk.target.start
            });
        }
        if boundary < hunk.source.end {
            return None;
        }
        if boundary == hunk.source.end {
            return Some(hunk.target.end);
        }
        shift = hunk.target.end as isize - hunk.source.end as isize;
    }
    boundary.checked_add_signed(shift)
}

fn project_side(
    text: &str,
    regions: &[MarkerRegion],
    stage: Option<&str>,
    side: impl Fn(&MarkerRegion) -> &Range<usize>,
) -> Vec<Option<Range<usize>>> {
    let Some(stage) = stage else {
        return vec![None; regions.len()];
    };
    let mut projection = String::new();
    let mut ranges = Vec::with_capacity(regions.len());
    let mut previous = 0;
    for marker in regions {
        projection.push_str(&text[previous..marker.whole.start]);
        let start = projection.len();
        projection.push_str(&text[side(marker).clone()]);
        ranges.push(start..projection.len());
        previous = marker.whole.end;
    }
    projection.push_str(&text[previous..]);
    let diff = line_ranges(&projection, stage);
    ranges
        .into_iter()
        .map(|range| {
            let snippet = &projection[range.clone()];
            if let Some((start, end)) =
                translate(&diff, range.start, true).zip(translate(&diff, range.end, false))
                && let Some(stage_text) = stage.get(start..end)
                && (stage_text == snippet
                    || end == stage.len() && snippet.strip_suffix('\n') == Some(stage_text))
            {
                return Some(start..end);
            }
            if snippet.is_empty() {
                return None;
            }
            let mut occurrences = stage.match_indices(snippet).filter(|(start, _)| {
                *start == 0 || stage.as_bytes().get(start - 1) == Some(&b'\n')
            });
            let (start, _) = occurrences.next()?;
            occurrences
                .next()
                .is_none()
                .then_some(start..start + snippet.len())
        })
        .collect()
}

pub(super) fn index_regions(text: &str, regions: &[MarkerRegion], stages: &Sides) -> Vec<Sides> {
    let ours_ranges = project_side(text, regions, stages.ours.as_deref(), |marker| &marker.ours);
    let theirs_ranges = project_side(text, regions, stages.theirs.as_deref(), |marker| {
        &marker.theirs
    });
    let ours_to_base = stages
        .ours
        .as_ref()
        .zip(stages.base.as_ref())
        .map(|(side, base)| line_ranges(side, base));
    let theirs_to_base = stages
        .theirs
        .as_ref()
        .zip(stages.base.as_ref())
        .map(|(side, base)| line_ranges(side, base));
    let base_range = |range: &Range<usize>, diff: &[DiffRange]| {
        translate(diff, range.start, false)
            .zip(translate(diff, range.end, true))
            .map(|(start, end)| start..end)
    };
    ours_ranges
        .into_iter()
        .zip(theirs_ranges)
        .map(|(ours_range, theirs_range)| {
            let base = if let Some(base) = &stages.base {
                let ours_base = ours_range
                    .as_ref()
                    .zip(ours_to_base.as_ref())
                    .and_then(|(range, diff)| base_range(range, diff));
                let theirs_base = theirs_range
                    .as_ref()
                    .zip(theirs_to_base.as_ref())
                    .and_then(|(range, diff)| base_range(range, diff));
                ours_base
                    .zip(theirs_base)
                    .filter(|(ours, theirs)| ours == theirs)
                    .and_then(|(range, _)| base.get(range).map(str::to_owned))
            } else {
                Some(String::new())
            };
            Sides {
                base,
                ours: ours_range
                    .zip(stages.ours.as_ref())
                    .and_then(|(range, text)| text.get(range).map(str::to_owned)),
                theirs: theirs_range
                    .zip(stages.theirs.as_ref())
                    .and_then(|(range, text)| text.get(range).map(str::to_owned)),
            }
        })
        .collect()
}

pub(super) fn simple(sides: &Sides) -> Option<&str> {
    let (ours, theirs) = (sides.ours.as_deref()?, sides.theirs.as_deref()?);
    if ours == theirs || sides.base.as_deref() == Some(theirs) {
        Some(ours)
    } else if sides.base.as_deref() == Some(ours) {
        Some(theirs)
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AutomaticMerge {
    Resolved(String),
    Partial { text: String, sides: Sides },
    Ambiguous,
}

#[derive(Clone, Copy)]
enum Side {
    Ours,
    Theirs,
}

fn compatible<'a>(base: &str, ours: &'a str, theirs: &'a str) -> Option<&'a str> {
    if ours == theirs || base == theirs {
        Some(ours)
    } else if base == ours {
        Some(theirs)
    } else {
        None
    }
}

fn overlapping(first: &Range<usize>, next: &Range<usize>) -> bool {
    next.start < first.end || next.start == first.start
}

fn compose(
    base: &str,
    range: Range<usize>,
    edits: impl Iterator<Item = (Range<usize>, impl AsRef<str>)>,
) -> String {
    let mut result = String::new();
    let mut cursor = range.start;
    for (edit, replacement) in edits {
        result.push_str(&base[cursor..edit.start]);
        result.push_str(replacement.as_ref());
        cursor = edit.end;
    }
    result.push_str(&base[cursor..range.end]);
    result
}

fn changes<T>(
    ours: Vec<(Range<usize>, T)>,
    theirs: Vec<(Range<usize>, T)>,
) -> Vec<(Range<usize>, T, Side)> {
    let mut edits = ours
        .into_iter()
        .map(|(range, text)| (range, text, Side::Ours))
        .chain(
            theirs
                .into_iter()
                .map(|(range, text)| (range, text, Side::Theirs)),
        )
        .collect::<Vec<_>>();
    edits.sort_by_key(|(range, _, _)| (range.start, range.end));
    edits
}

fn token_merge(base: &str, ours: &str, theirs: &str) -> Option<String> {
    let edits = changes(
        language::text_diff(base, ours),
        language::text_diff(base, theirs),
    );
    let mut merged = Vec::new();
    for (range, text, _) in edits {
        if let Some((previous_range, previous_text)) = merged.last()
            && overlapping(previous_range, &range)
        {
            if *previous_range == range && *previous_text == text {
                continue;
            }
            return None;
        }
        merged.push((range, text));
    }
    Some(compose(base, 0..base.len(), merged.into_iter()))
}

pub(super) fn merge(sides: &Sides, use_tokens: bool) -> AutomaticMerge {
    if let Some(text) = simple(sides) {
        return AutomaticMerge::Resolved(text.into());
    }
    let (Some(base), Some(ours), Some(theirs)) = (&sides.base, &sides.ours, &sides.theirs) else {
        return AutomaticMerge::Ambiguous;
    };
    let diff = |side: &str| {
        line_ranges(base, side)
            .into_iter()
            .map(|range| (range.source, side[range.target].to_owned()))
            .collect()
    };
    let edits = changes(diff(ours), diff(theirs));
    let mut text = String::new();
    let mut resolved_base = String::new();
    let mut resolved_ours = String::new();
    let mut resolved_theirs = String::new();
    let mut cursor = 0;
    let mut index = 0;
    let mut resolved = 0;
    let mut unresolved = 0;
    while let Some((first, _, _)) = edits.get(index) {
        let mut group = first.clone();
        let first_index = index;
        index += 1;
        while let Some((next, _, _)) = edits.get(index) {
            if !overlapping(&group, next) {
                break;
            }
            group.end = group.end.max(next.end);
            index += 1;
        }
        let unchanged = &base[cursor..group.start];
        for target in [
            &mut text,
            &mut resolved_base,
            &mut resolved_ours,
            &mut resolved_theirs,
        ] {
            target.push_str(unchanged);
        }
        let group_edits = &edits[first_index..index];
        let ours = compose(
            base,
            group.clone(),
            group_edits
                .iter()
                .filter(|(_, _, side)| matches!(side, Side::Ours))
                .map(|(range, text, _)| (range.clone(), text)),
        );
        let theirs = compose(
            base,
            group.clone(),
            group_edits
                .iter()
                .filter(|(_, _, side)| matches!(side, Side::Theirs))
                .map(|(range, text, _)| (range.clone(), text)),
        );
        let group_base = &base[group.clone()];
        let compatible = compatible(group_base, &ours, &theirs)
            .map(str::to_owned)
            .or_else(|| {
                (use_tokens
                    && [group_base, &ours, &theirs]
                        .iter()
                        .all(|text| text.len() <= 4096 && text.lines().count() == 1))
                .then(|| token_merge(group_base, &ours, &theirs))
                .flatten()
            });
        if let Some(merged) = compatible {
            resolved += 1;
            for target in [
                &mut text,
                &mut resolved_base,
                &mut resolved_ours,
                &mut resolved_theirs,
            ] {
                target.push_str(&merged);
            }
        } else {
            unresolved += 1;
            text.push_str("<<<<<<< Ours\n");
            push_section(&mut text, &ours);
            text.push_str("||||||| Base\n");
            push_section(&mut text, group_base);
            text.push_str("=======\n");
            push_section(&mut text, &theirs);
            text.push_str(">>>>>>> Theirs\n");
            resolved_base.push_str(group_base);
            resolved_ours.push_str(&ours);
            resolved_theirs.push_str(&theirs);
        }
        cursor = group.end;
    }
    for target in [
        &mut text,
        &mut resolved_base,
        &mut resolved_ours,
        &mut resolved_theirs,
    ] {
        target.push_str(&base[cursor..]);
    }
    if unresolved == 0 {
        AutomaticMerge::Resolved(text)
    } else if resolved == 0 {
        AutomaticMerge::Ambiguous
    } else {
        AutomaticMerge::Partial {
            text,
            sides: Sides {
                base: Some(resolved_base),
                ours: Some(resolved_ours),
                theirs: Some(resolved_theirs),
            },
        }
    }
}

fn push_section(target: &mut String, text: &str) {
    target.push_str(text);
    if !text.is_empty() && !text.ends_with('\n') {
        target.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn versions(base: &str, ours: &str, theirs: &str) -> Sides {
        Sides {
            base: Some(base.into()),
            ours: Some(ours.into()),
            theirs: Some(theirs.into()),
        }
    }

    #[test]
    fn test_three_way_automatic_merge() {
        for (base, ours, theirs, expected) in [
            ("a\n", "a\n", "b\n", "b\n"),
            ("a\n", "b\n", "a\n", "b\n"),
            ("a\n", "x\na\n", "x\na\n", "x\na\n"),
            ("a\nb\nc\n", "b\nc\n", "a\nb\n", "b\n"),
            (
                "width=100;\nheight=200;\n",
                "width=150;\nheight=200;\n",
                "width=100;\nheight=250;\n",
                "width=150;\nheight=250;\n",
            ),
            (
                "train(model, 10, false);\n",
                "train(model, 20, false);\n",
                "train(model, 10, true);\n",
                "train(model, 20, true);\n",
            ),
            (
                "let café = f(10, false);",
                "let café = f(20, false);",
                "let café = f(10, true);",
                "let café = f(20, true);",
            ),
            ("a\r\nb\r\n", "A\r\nb\r\n", "a\r\nB\r\n", "A\r\nB\r\n"),
            ("a\nb", "A\nb", "a\nB", "A\nB"),
            ("", "", "added", "added"),
            ("", "", "", ""),
        ] {
            assert_eq!(
                merge(&versions(base, ours, theirs), true),
                AutomaticMerge::Resolved(expected.into())
            );
        }
    }

    #[test]
    fn test_overlapping_edits_remain_ambiguous() {
        for (base, ours, theirs) in [
            ("step(10);\n", "step(20);\n", "step(30);\n"),
            ("", "a\n", "b\n"),
            ("a\n", "a\nx\n", "a\ny\n"),
            ("line\n", "", "modified\n"),
            ("same\nsame\n", "same\n", "same\nchanged\n"),
        ] {
            assert_eq!(
                merge(&versions(base, ours, theirs), true),
                AutomaticMerge::Ambiguous
            );
        }
    }

    #[test]
    fn test_partial_resolution_preserves_both_choices() {
        let sides = versions(
            "a\nunchanged\nvalue=1\n",
            "A\nunchanged\nvalue=2\n",
            "a\nunchanged\nvalue=3\n",
        );
        let AutomaticMerge::Partial { text, sides } = merge(&sides, true) else {
            panic!("expected partial resolution");
        };
        assert!(text.starts_with("A\nunchanged\n"));
        assert_eq!(markers(&text).regions.len(), 1);
        assert_eq!(sides.ours.as_deref(), Some("A\nunchanged\nvalue=2\n"));
        assert_eq!(sides.theirs.as_deref(), Some("A\nunchanged\nvalue=3\n"));
    }

    #[test]
    fn test_recover_base_from_the_index_for_merge_and_diff3_markers() {
        for base_marker in ["", "||||||| base\noriginal\n"] {
            let text = format!(
                "leading\n<<<<<<< HEAD\nours\n{base_marker}=======\ntheirs\n>>>>>>> incoming\ntrailing\n"
            );
            let parsed = markers(&text);
            assert_eq!(parsed.regions.len(), 1);
            let stages = versions(
                "leading\noriginal\ntrailing\n",
                "leading\nours\ntrailing\n",
                "leading\ntheirs\ntrailing\n",
            );
            assert_eq!(
                index_regions(&text, &parsed.regions, &stages),
                vec![versions("original\n", "ours\n", "theirs\n")]
            );
        }
        assert!(markers("<<<<<<< HEAD\npartial\n").incomplete);
    }
}
