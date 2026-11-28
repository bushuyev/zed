use std::ops::Range;

pub(super) type Padding = [Vec<(u32, u32)>; 3];

pub(super) fn align(ours: &str, result: &str, theirs: &str) -> Padding {
    let mut edits = Vec::new();
    for (pane, side) in [(0, ours), (2, theirs)] {
        edits.extend(
            language::line_diff(result, side)
                .into_iter()
                .map(|(base, changed)| (base, changed, pane)),
        );
    }
    edits.sort_by_key(|(base, _, _)| (base.start, base.end));
    let mut padding: Padding = Default::default();
    let mut rows = [0; 3];
    let mut result_cursor = 0;
    let mut index = 0;
    while let Some((first, _, _)) = edits.get(index) {
        let group_start = index;
        let mut group = first.clone();
        index += 1;
        while let Some((next, _, _)) = edits.get(index) {
            if next.start >= group.end && next.start != group.start {
                break;
            }
            group.end = group.end.max(next.end);
            index += 1;
        }
        let unchanged = group.start - result_cursor;
        let base_length = length(&group);
        let mut lengths = [base_length; 3];
        for (before, after, pane) in &edits[group_start..index] {
            lengths[*pane] = lengths[*pane] - length(before) + length(after);
        }
        let height = lengths.into_iter().max().unwrap_or(0);
        for (pane, rows) in rows.iter_mut().enumerate() {
            *rows += unchanged + lengths[pane];
            if lengths[pane] < height {
                padding[pane].push((*rows, height - lengths[pane]));
            }
        }
        result_cursor = group.end;
    }
    padding
}

fn length(range: &Range<u32>) -> u32 {
    range.end - range.start
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_align_diff_regions() {
        let ours = "first\nours\ncommon\nend\n";
        let result = "first\n<<<<<<< Ours\nours\n=======\ntheirs\n>>>>>>> Theirs\ncommon\nend\n";
        let theirs = "first\ntheirs\ncommon\nextra\nend\n";
        let [ours, result, theirs] = align(ours, result, theirs);
        assert_eq!(ours, vec![(2, 4), (3, 1)]);
        assert_eq!(result, vec![(7, 1)]);
        assert_eq!(theirs, vec![(2, 4)]);
    }
}
