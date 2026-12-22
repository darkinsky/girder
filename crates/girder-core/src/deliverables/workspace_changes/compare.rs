//! Line comparison of two whole-file texts.
//!
//! Upstream `packages/deliverables/workspace-changes/src/compare.ts`. A timeout degrades to
//! whole-file replacement.

use std::time::{Duration, Instant};

use super::types::WorkspaceDiffHunk;

/// Context lines around each change, the unified-diff default.
const CONTEXT_LINES: usize = 3;

/// Hunks, whether the timeout degraded them, and the changed-line totals they carry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comparison {
    /// Unified hunks.
    pub hunks: Vec<WorkspaceDiffHunk>,
    /// True when the line comparison exceeded the timeout.
    pub coarse: bool,
    /// Lines added.
    pub added: u64,
    /// Lines deleted.
    pub deleted: u64,
}

fn terminated(text: &str) -> String {
    if text.is_empty() || text.ends_with('\n') {
        text.to_owned()
    } else {
        format!("{text}\n")
    }
}

fn lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        Vec::new()
    } else {
        text[..text.len() - 1]
            .split('\n')
            .map(ToOwned::to_owned)
            .collect()
    }
}

/// Compare two texts line by line. A `None` side means the file did not exist.
#[must_use]
pub fn compare_text(before: Option<&str>, after: Option<&str>, timeout_ms: u64) -> Comparison {
    let old_text = terminated(before.unwrap_or(""));
    let new_text = terminated(after.unwrap_or(""));
    let old_lines = lines(&old_text);
    let new_lines = lines(&new_text);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    let (hunks, coarse) = match myers_hunks(&old_lines, &new_lines, deadline) {
        Some(hunks) => (hunks, false),
        None => (
            vec![WorkspaceDiffHunk {
                old_start: 1,
                old_lines: old_lines.len() as u64,
                new_start: 1,
                new_lines: new_lines.len() as u64,
                lines: old_lines
                    .iter()
                    .map(|line| format!("-{line}"))
                    .chain(new_lines.iter().map(|line| format!("+{line}")))
                    .collect(),
            }],
            true,
        ),
    };
    let mut added = 0;
    let mut deleted = 0;
    for hunk in &hunks {
        for line in &hunk.lines {
            if line.starts_with('+') {
                added += 1;
            } else if line.starts_with('-') {
                deleted += 1;
            }
        }
    }
    Comparison {
        hunks,
        coarse,
        added,
        deleted,
    }
}

#[derive(Clone, Copy)]
enum Edit {
    Equal,
    Delete,
    Insert,
}

fn myers_hunks(
    old: &[String],
    new: &[String],
    deadline: Instant,
) -> Option<Vec<WorkspaceDiffHunk>> {
    let edits = myers(old, new, deadline)?;
    Some(hunks_from_edits(old, new, &edits))
}

fn myers(old: &[String], new: &[String], deadline: Instant) -> Option<Vec<Edit>> {
    if old.is_empty() && new.is_empty() {
        return Some(Vec::new());
    }
    let n = old.len();
    let m = new.len();
    let max = n + m;
    let offset = max as isize;
    let mut v = vec![0isize; 2 * max + 1];
    let mut trace = Vec::new();
    for d in 0..=max {
        if Instant::now() > deadline {
            return None;
        }
        trace.push(v.clone());
        let d = d as isize;
        let mut k = -d;
        while k <= d {
            let index = (k + offset) as usize;
            let mut x = if k == -d
                || (k != d && v[(k - 1 + offset) as usize] < v[(k + 1 + offset) as usize])
            {
                v[(k + 1 + offset) as usize]
            } else {
                v[(k - 1 + offset) as usize] + 1
            };
            let mut y = x - k;
            while (x as usize) < n && (y as usize) < m && old[x as usize] == new[y as usize] {
                x += 1;
                y += 1;
            }
            v[index] = x;
            if x as usize >= n && y as usize >= m {
                return Some(backtrack(old, new, &trace, offset));
            }
            k += 2;
        }
    }
    Some(backtrack(old, new, &trace, offset))
}

fn backtrack(old: &[String], new: &[String], trace: &[Vec<isize>], offset: isize) -> Vec<Edit> {
    let mut edits = Vec::new();
    let mut x = old.len() as isize;
    let mut y = new.len() as isize;
    for (d, v) in trace.iter().enumerate().rev() {
        let d = d as isize;
        let k = x - y;
        let prev_k =
            if k == -d || (k != d && v[(k - 1 + offset) as usize] < v[(k + 1 + offset) as usize]) {
                k + 1
            } else {
                k - 1
            };
        let prev_x = v[(prev_k + offset) as usize];
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            edits.push(Edit::Equal);
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            if x == prev_x {
                edits.push(Edit::Insert);
                y -= 1;
            } else {
                edits.push(Edit::Delete);
                x -= 1;
            }
        }
    }
    edits.reverse();
    edits
}

fn hunks_from_edits(old: &[String], new: &[String], edits: &[Edit]) -> Vec<WorkspaceDiffHunk> {
    if edits.iter().all(|edit| matches!(edit, Edit::Equal)) {
        return Vec::new();
    }
    let mut marks = Vec::with_capacity(edits.len());
    let mut oi = 0usize;
    let mut ni = 0usize;
    for edit in edits {
        marks.push((oi, ni, *edit));
        match edit {
            Edit::Equal => {
                oi += 1;
                ni += 1;
            }
            Edit::Delete => oi += 1,
            Edit::Insert => ni += 1,
        }
    }
    let changed: Vec<usize> = marks
        .iter()
        .enumerate()
        .filter(|(_, (_, _, edit))| !matches!(edit, Edit::Equal))
        .map(|(index, _)| index)
        .collect();
    if changed.is_empty() {
        return Vec::new();
    }
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut start = changed[0].saturating_sub(CONTEXT_LINES);
    let mut end = (changed[0] + CONTEXT_LINES + 1).min(marks.len());
    for &index in &changed[1..] {
        let next_start = index.saturating_sub(CONTEXT_LINES);
        if next_start <= end {
            end = (index + CONTEXT_LINES + 1).min(marks.len());
        } else {
            groups.push((start, end));
            start = next_start;
            end = (index + CONTEXT_LINES + 1).min(marks.len());
        }
    }
    groups.push((start, end));

    groups
        .into_iter()
        .map(|(start, end)| {
            let slice = &marks[start..end];
            let old_start_idx = slice.first().map(|(oi, _, _)| *oi).unwrap_or(0);
            let new_start_idx = slice.first().map(|(_, ni, _)| *ni).unwrap_or(0);
            let mut old_count = 0u64;
            let mut new_count = 0u64;
            let mut lines = Vec::new();
            for (oi, ni, edit) in slice {
                match edit {
                    Edit::Equal => {
                        old_count += 1;
                        new_count += 1;
                        lines.push(format!(" {}", old[*oi]));
                    }
                    Edit::Delete => {
                        old_count += 1;
                        lines.push(format!("-{}", old[*oi]));
                    }
                    Edit::Insert => {
                        new_count += 1;
                        lines.push(format!("+{}", new[*ni]));
                    }
                }
            }
            WorkspaceDiffHunk {
                old_start: if old_count == 0 {
                    1
                } else {
                    old_start_idx as u64 + 1
                },
                old_lines: old_count,
                new_start: if new_count == 0 {
                    1
                } else {
                    new_start_idx as u64 + 1
                },
                new_lines: new_count,
                lines,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::compare_text;

    #[test]
    fn yields_unified_hunks_with_context_and_counts_only_changed_lines() {
        let before = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"].join("\n");
        let after = ["a", "b", "c", "D", "e", "f", "g", "h", "i", "j", "k"].join("\n");
        let result = compare_text(Some(&before), Some(&after), 100);
        assert!(!result.coarse);
        assert_eq!(result.added, 2);
        assert_eq!(result.deleted, 1);
        assert_eq!(result.hunks.len(), 1);
        assert_eq!(result.hunks[0].old_start, 1);
        assert_eq!(result.hunks[0].old_lines, 10);
        assert_eq!(result.hunks[0].new_start, 1);
        assert_eq!(result.hunks[0].new_lines, 11);
        assert_eq!(
            result.hunks[0].lines,
            [
                " a", " b", " c", "-d", "+D", " e", " f", " g", " h", " i", " j", "+k"
            ]
        );

        let far_before = format!("{before}\n{}\nend", "z\n".repeat(10).trim_end_matches('\n'));
        let far_after = format!("{after}\n{}\nEND", "z\n".repeat(10).trim_end_matches('\n'));
        let far = compare_text(Some(&far_before), Some(&far_after), 100);
        let spans: Vec<_> = far
            .hunks
            .iter()
            .map(|hunk| {
                (
                    hunk.old_start,
                    hunk.old_lines,
                    hunk.new_start,
                    hunk.new_lines,
                )
            })
            .collect();
        assert_eq!(spans, [(1, 13, 1, 14), (18, 4, 19, 4)]);
    }

    #[test]
    fn treats_a_missing_side_as_no_lines_and_an_unterminated_last_line_by_content() {
        let created = compare_text(None, Some("x\ny\n"), 100);
        assert_eq!(created.added, 2);
        assert_eq!(created.deleted, 0);
        assert_eq!(created.hunks[0].old_start, 1);
        assert_eq!(created.hunks[0].old_lines, 0);
        assert_eq!(created.hunks[0].new_start, 1);
        assert_eq!(created.hunks[0].new_lines, 2);

        let deleted = compare_text(Some("x\n"), None, 100);
        assert_eq!(deleted.added, 0);
        assert_eq!(deleted.deleted, 1);

        let unterminated = compare_text(Some("last"), Some("last\nadded"), 100);
        assert_eq!(unterminated.added, 1);
        assert_eq!(unterminated.deleted, 0);

        assert_eq!(
            compare_text(Some("same\n"), Some("same\n"), 100),
            super::Comparison {
                hunks: Vec::new(),
                coarse: false,
                added: 0,
                deleted: 0,
            }
        );
        assert_eq!(
            compare_text(None, None, 100),
            super::Comparison {
                hunks: Vec::new(),
                coarse: false,
                added: 0,
                deleted: 0,
            }
        );
    }

    #[test]
    fn degrades_to_whole_file_replacement_once_the_timeout_passes() {
        let before = (0..4000)
            .map(|i| format!("old {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let after = (0..4000)
            .map(|i| format!("new {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = compare_text(Some(&before), Some(&after), 1);
        assert!(result.coarse);
        assert_eq!(result.added, 4000);
        assert_eq!(result.deleted, 4000);
        assert_eq!(result.hunks.len(), 1);
        assert_eq!(result.hunks[0].old_start, 1);
        assert_eq!(result.hunks[0].old_lines, 4000);
        assert_eq!(result.hunks[0].new_start, 1);
        assert_eq!(result.hunks[0].new_lines, 4000);
        assert_eq!(result.hunks[0].lines[0], "-old 0");
        assert_eq!(
            result.hunks[0].lines.last().map(String::as_str),
            Some("+new 3999")
        );

        let created = compare_text(None, Some(&format!("{after}\n{before}")), 1);
        assert!(created.coarse);
        assert_eq!(created.added, 8000);
        assert_eq!(created.deleted, 0);
        assert_eq!(created.hunks[0].old_lines, 0);
        assert_eq!(created.hunks[0].new_lines, 8000);
    }
}
