//! Line-level and inline character-level diff computation for side-by-side split tabs.
//!
//! Designed to run live as the user edits either tab:
//! - Identical lines (including once an edit brings two panes back in sync) produce
//!   `LineDiffKind::Equal` with no highlight ranges, so diff colors disappear immediately.
//! - Uses prefix/suffix trimming + DP LCS over line hashes for accurate alignment on
//!   typical notes, with a linear fallback when the changed interior exceeds the DP cell budget.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Maximum `left_mid * right_mid` DP table cells before falling back to linear comparison.
const MAX_LCS_CELLS: usize = 400_000;
/// Maximum `a_chars * b_chars` for character-level LCS on a single modified line pair.
const MAX_CHAR_LCS_CELLS: usize = 40_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineDiffKind {
    Equal,
    Added,
    Removed,
    Modified,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneDiff {
    /// One entry per logical line (`content.split('\n')`).
    pub lines: Vec<LineDiffKind>,
    /// Sorted, non-overlapping byte ranges in this pane's full text where characters differ
    /// on `Modified` lines.
    pub inline_byte_ranges: Vec<(usize, usize)>,
    /// Number of lines whose kind is not `LineDiffKind::Equal`.
    pub diff_line_count: usize,
}

/// Monotonically increasing line-to-line anchors between two documents (`left` and `right`),
/// used for diff-aware synchronized scrolling in split view.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineAlignment {
    pub left_len: usize,
    pub right_len: usize,
    /// Sorted pairs `(left_line_idx, right_line_idx)` for matched (`Equal`) and paired
    /// (`Modified`) lines.
    pub anchors: Vec<(usize, usize)>,
}

impl LineAlignment {
    /// Maps a continuous line position in `left` (`0.0..=left_len`) to the corresponding
    /// continuous line position in `right` (`0.0..=right_len`) using piecewise-linear
    /// interpolation between matching/paired line anchors.
    pub fn map_left_to_right(&self, left_pos: f32) -> f32 {
        map_piecewise(left_pos, self.left_len, self.right_len, &self.anchors, false)
    }

    /// Inverse of [`Self::map_left_to_right`]: maps a continuous line position in `right`
    /// back to `left`.
    pub fn map_right_to_left(&self, right_pos: f32) -> f32 {
        map_piecewise(right_pos, self.right_len, self.left_len, &self.anchors, true)
    }
}

fn map_piecewise(
    pos: f32,
    src_len: usize,
    dst_len: usize,
    anchors: &[(usize, usize)],
    swap: bool,
) -> f32 {
    if src_len == 0 || dst_len == 0 {
        return 0.0;
    }
    let clamped = pos.clamp(0.0, src_len as f32);
    let get = |idx: usize| -> (f32, f32) {
        let (l, r) = anchors[idx];
        if swap {
            (r as f32, l as f32)
        } else {
            (l as f32, r as f32)
        }
    };

    // Binary search first anchor whose source line > clamped
    let right_idx = anchors.partition_point(|&(l, r)| {
        let s = if swap { r } else { l } as f32;
        s <= clamped
    });

    let (s0, d0) = if right_idx == 0 {
        (0.0, 0.0)
    } else {
        get(right_idx - 1)
    };
    let (s1, d1) = if right_idx >= anchors.len() {
        (src_len as f32, dst_len as f32)
    } else {
        get(right_idx)
    };

    if (s1 - s0).abs() < f32::EPSILON {
        d0
    } else {
        let t = ((clamped - s0) / (s1 - s0)).clamp(0.0, 1.0);
        d0 + t * (d1 - d0)
    }
}

/// Maps a continuous line position from `src_col` to `dst_col` using pairwise alignments
/// relative to pane 0 (`alignments[k - 1]` aligns pane 0 -> pane `k`).
pub fn map_line_pos_between_panes(
    alignments: &[LineAlignment],
    src_col: usize,
    dst_col: usize,
    src_pos: f32,
) -> f32 {
    if src_col == dst_col {
        return src_pos;
    }
    let base_pos = if src_col == 0 {
        src_pos
    } else if let Some(al) = alignments.get(src_col - 1) {
        al.map_right_to_left(src_pos)
    } else {
        src_pos
    };
    if dst_col == 0 {
        base_pos
    } else if let Some(al) = alignments.get(dst_col - 1) {
        al.map_left_to_right(base_pos)
    } else {
        base_pos
    }
}

/// Converts a ScrollArea `offset_y` into a continuous logical line position (`0.0..=line_ys.len()`).
pub fn scroll_y_to_line_pos(offset_y: f32, line_ys: &[f32], editor_bottom_y: f32) -> f32 {
    if line_ys.is_empty() {
        return 0.0;
    }
    if offset_y <= line_ys[0] {
        return 0.0;
    }
    if offset_y >= editor_bottom_y {
        return line_ys.len() as f32;
    }
    let idx = line_ys.partition_point(|&y| y <= offset_y);
    let line = idx.saturating_sub(1);
    let y0 = line_ys[line];
    let y1 = line_ys.get(line + 1).copied().unwrap_or(editor_bottom_y);
    let frac = if y1 > y0 + f32::EPSILON {
        ((offset_y - y0) / (y1 - y0)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    line as f32 + frac
}

/// Converts a continuous logical line position back into a clamped ScrollArea `offset_y`.
pub fn line_pos_to_scroll_y(
    line_pos: f32,
    line_ys: &[f32],
    editor_bottom_y: f32,
    max_offset_y: f32,
) -> f32 {
    if line_ys.is_empty() || max_offset_y <= 0.0 {
        return 0.0;
    }
    if line_pos <= 0.0 {
        return 0.0;
    }
    if line_pos >= line_ys.len() as f32 {
        return max_offset_y;
    }
    let line = (line_pos.floor() as usize).min(line_ys.len() - 1);
    let frac = (line_pos - line as f32).clamp(0.0, 1.0);
    let y0 = line_ys[line];
    let y1 = line_ys.get(line + 1).copied().unwrap_or(editor_bottom_y);
    let y = y0 + frac * (y1 - y0).max(0.0);
    y.clamp(0.0, max_offset_y)
}

impl PaneDiff {
    fn from_parts(lines: Vec<LineDiffKind>, mut inline_byte_ranges: Vec<(usize, usize)>) -> Self {
        inline_byte_ranges.retain(|&(s, e)| s < e);
        inline_byte_ranges.sort_unstable();
        let merged = merge_ranges(inline_byte_ranges);
        let diff_line_count = lines.iter().filter(|&&k| k != LineDiffKind::Equal).count();
        Self {
            lines,
            inline_byte_ranges: merged,
            diff_line_count,
        }
    }
}

#[derive(Clone, Copy)]
struct LineSlice<'a> {
    /// Line text without trailing `\r` or `\n` (used for content comparison).
    trimmed: &'a str,
    /// Byte offset of this line's start in the full buffer.
    byte_start: usize,
    /// Hash of `trimmed` for fast LCS equality checks.
    hash: u64,
}

fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

pub fn content_hash(text: &str) -> u64 {
    hash_str(text)
}

fn split_lines(text: &str) -> Vec<LineSlice<'_>> {
    let mut out = Vec::new();
    let mut byte_start = 0usize;
    for part in text.split('\n') {
        let trimmed = part.strip_suffix('\r').unwrap_or(part);
        out.push(LineSlice {
            trimmed,
            byte_start,
            hash: hash_str(trimmed),
        });
        byte_start += part.len() + 1;
    }
    out
}

fn lines_equal(a: LineSlice<'_>, b: LineSlice<'_>) -> bool {
    a.hash == b.hash && a.trimmed == b.trimmed
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffOp {
    Equal(usize, usize),
    Remove(usize),
    Add(usize),
}

/// Computes line-level + inline character-level diffs between two panes (`left` and `right`).
#[cfg(test)]
pub fn compute_two_pane_diff(left: &str, right: &str) -> (PaneDiff, PaneDiff) {
    let (l, r, _align) = compute_two_pane_diff_with_alignment(left, right);
    (l, r)
}

/// Computes line-level + inline character-level diffs together with monotonic line anchors
/// between `left` and `right`.
pub fn compute_two_pane_diff_with_alignment(
    left: &str,
    right: &str,
) -> (PaneDiff, PaneDiff, LineAlignment) {
    let left_lines = split_lines(left);
    let right_lines = split_lines(right);

    let mut left_kinds = vec![LineDiffKind::Equal; left_lines.len()];
    let mut right_kinds = vec![LineDiffKind::Equal; right_lines.len()];
    let mut left_inline = Vec::new();
    let mut right_inline = Vec::new();
    let mut anchors = Vec::with_capacity(left_lines.len().min(right_lines.len()));

    if left == right {
        for i in 0..left_lines.len() {
            anchors.push((i, i));
        }
        return (
            PaneDiff::from_parts(left_kinds, left_inline),
            PaneDiff::from_parts(right_kinds, right_inline),
            LineAlignment {
                left_len: left_lines.len(),
                right_len: right_lines.len(),
                anchors,
            },
        );
    }

    // 1. Skip common prefix
    let mut prefix = 0usize;
    let min_len = left_lines.len().min(right_lines.len());
    while prefix < min_len && lines_equal(left_lines[prefix], right_lines[prefix]) {
        anchors.push((prefix, prefix));
        prefix += 1;
    }

    // 2. Skip common suffix
    let mut suffix = 0usize;
    while suffix < (left_lines.len() - prefix)
        && suffix < (right_lines.len() - prefix)
        && lines_equal(
            left_lines[left_lines.len() - 1 - suffix],
            right_lines[right_lines.len() - 1 - suffix],
        )
    {
        suffix += 1;
    }

    let left_mid_end = left_lines.len() - suffix;
    let right_mid_end = right_lines.len() - suffix;
    let n = left_mid_end - prefix;
    let m = right_mid_end - prefix;

    if n == 0 && m == 0 {
        for s in 0..suffix {
            anchors.push((left_mid_end + s, right_mid_end + s));
        }
        return (
            PaneDiff::from_parts(left_kinds, left_inline),
            PaneDiff::from_parts(right_kinds, right_inline),
            LineAlignment {
                left_len: left_lines.len(),
                right_len: right_lines.len(),
                anchors,
            },
        );
    }

    let ops = if n == 0 {
        (prefix..right_mid_end).map(DiffOp::Add).collect()
    } else if m == 0 {
        (prefix..left_mid_end).map(DiffOp::Remove).collect()
    } else if n.saturating_mul(m) <= MAX_LCS_CELLS {
        lcs_diff_ops(&left_lines[prefix..left_mid_end], &right_lines[prefix..right_mid_end], prefix)
    } else {
        linear_fallback_ops(&left_lines[prefix..left_mid_end], &right_lines[prefix..right_mid_end], prefix)
    };

    // Group adjacent Remove/Add runs so overlapping lines become Modified pairs with inline diffs.
    let mut idx = 0usize;
    while idx < ops.len() {
        if let DiffOp::Equal(li, ri) = ops[idx] {
            anchors.push((li, ri));
            idx += 1;
            continue;
        }
        let mut removed = Vec::new();
        let mut added = Vec::new();
        while idx < ops.len() && !matches!(ops[idx], DiffOp::Equal(_, _)) {
            match ops[idx] {
                DiffOp::Remove(li) => removed.push(li),
                DiffOp::Add(ri) => added.push(ri),
                DiffOp::Equal(_, _) => unreachable!(),
            }
            idx += 1;
        }
        let paired = removed.len().min(added.len());
        for k in 0..paired {
            let li = removed[k];
            let ri = added[k];
            left_kinds[li] = LineDiffKind::Modified;
            right_kinds[ri] = LineDiffKind::Modified;
            anchors.push((li, ri));
            compute_inline_char_diff(
                left_lines[li],
                right_lines[ri],
                &mut left_inline,
                &mut right_inline,
            );
        }
        for &li in &removed[paired..] {
            left_kinds[li] = LineDiffKind::Removed;
        }
        for &ri in &added[paired..] {
            right_kinds[ri] = LineDiffKind::Added;
        }
    }

    for s in 0..suffix {
        anchors.push((left_mid_end + s, right_mid_end + s));
    }

    (
        PaneDiff::from_parts(left_kinds, left_inline),
        PaneDiff::from_parts(right_kinds, right_inline),
        LineAlignment {
            left_len: left_lines.len(),
            right_len: right_lines.len(),
            anchors,
        },
    )
}

/// Computes diffs across 2 or more split panes.
/// - For 2 panes: symmetric comparison between pane 0 and pane 1.
/// - For 3+ panes: each pane `k >= 1` is compared against pane 0 (the reference pane),
///   and pane 0 highlights lines that differ from at least one other pane.
#[cfg(test)]
pub fn compute_multi_pane_diffs(contents: &[&str]) -> Vec<PaneDiff> {
    compute_multi_pane_diffs_with_alignments(contents).0
}

/// Computes both per-pane diffs and pairwise line alignments relative to pane 0
/// (`alignments[k - 1]` maps pane 0 <-> pane `k`).
pub fn compute_multi_pane_diffs_with_alignments(
    contents: &[&str],
) -> (Vec<PaneDiff>, Vec<LineAlignment>) {
    if contents.len() < 2 {
        return (Vec::new(), Vec::new());
    }
    if contents.len() == 2 {
        let (left, right, align) = compute_two_pane_diff_with_alignment(contents[0], contents[1]);
        return (vec![left, right], vec![align]);
    }

    let base_line_count = split_lines(contents[0]).len();
    let mut base_kinds = vec![LineDiffKind::Equal; base_line_count];
    let mut base_inline = Vec::new();
    let mut others = Vec::with_capacity(contents.len() - 1);
    let mut alignments = Vec::with_capacity(contents.len() - 1);

    for &other in &contents[1..] {
        let (base_diff, other_diff, align) = compute_two_pane_diff_with_alignment(contents[0], other);
        for (slot, &kind) in base_kinds.iter_mut().zip(base_diff.lines.iter()) {
            if kind != LineDiffKind::Equal {
                *slot = match (*slot, kind) {
                    (LineDiffKind::Equal, k) => k,
                    (LineDiffKind::Modified, _) | (_, LineDiffKind::Modified) => LineDiffKind::Modified,
                    (existing, _) => existing,
                };
            }
        }
        base_inline.extend(base_diff.inline_byte_ranges);
        others.push(other_diff);
        alignments.push(align);
    }

    let mut result = Vec::with_capacity(contents.len());
    result.push(PaneDiff::from_parts(base_kinds, base_inline));
    result.extend(others);
    (result, alignments)
}

fn lcs_diff_ops(left: &[LineSlice<'_>], right: &[LineSlice<'_>], base_offset: usize) -> Vec<DiffOp> {
    let n = left.len();
    let m = right.len();
    let stride = m + 1;
    let mut dp = vec![0u32; (n + 1) * stride];

    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * stride + j] = if lines_equal(left[i], right[j]) {
                dp[(i + 1) * stride + (j + 1)] + 1
            } else {
                dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
            };
        }
    }

    let mut ops = Vec::with_capacity(n + m);
    let mut i = 0usize;
    let mut j = 0usize;
    while i < n && j < m {
        if lines_equal(left[i], right[j]) {
            ops.push(DiffOp::Equal(base_offset + i, base_offset + j));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
            ops.push(DiffOp::Remove(base_offset + i));
            i += 1;
        } else {
            ops.push(DiffOp::Add(base_offset + j));
            j += 1;
        }
    }
    while i < n {
        ops.push(DiffOp::Remove(base_offset + i));
        i += 1;
    }
    while j < m {
        ops.push(DiffOp::Add(base_offset + j));
        j += 1;
    }
    ops
}

fn linear_fallback_ops(
    left: &[LineSlice<'_>],
    right: &[LineSlice<'_>],
    base_offset: usize,
) -> Vec<DiffOp> {
    let min_len = left.len().min(right.len());
    let mut ops = Vec::with_capacity(left.len() + right.len());
    for k in 0..min_len {
        if lines_equal(left[k], right[k]) {
            ops.push(DiffOp::Equal(base_offset + k, base_offset + k));
        } else {
            ops.push(DiffOp::Remove(base_offset + k));
            ops.push(DiffOp::Add(base_offset + k));
        }
    }
    for k in min_len..left.len() {
        ops.push(DiffOp::Remove(base_offset + k));
    }
    for k in min_len..right.len() {
        ops.push(DiffOp::Add(base_offset + k));
    }
    ops
}

/// Computes inline byte ranges where characters differ between a paired `Modified` line.
fn compute_inline_char_diff(
    left: LineSlice<'_>,
    right: LineSlice<'_>,
    left_out: &mut Vec<(usize, usize)>,
    right_out: &mut Vec<(usize, usize)>,
) {
    let l_chars: Vec<(usize, char)> = left.trimmed.char_indices().collect();
    let r_chars: Vec<(usize, char)> = right.trimmed.char_indices().collect();

    let mut prefix = 0usize;
    let min_len = l_chars.len().min(r_chars.len());
    while prefix < min_len && l_chars[prefix].1 == r_chars[prefix].1 {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (l_chars.len() - prefix)
        && suffix < (r_chars.len() - prefix)
        && l_chars[l_chars.len() - 1 - suffix].1 == r_chars[r_chars.len() - 1 - suffix].1
    {
        suffix += 1;
    }

    let l_end = l_chars.len() - suffix;
    let r_end = r_chars.len() - suffix;
    let ln = l_end - prefix;
    let rn = r_end - prefix;

    let char_byte_end = |chars: &[(usize, char)], trimmed_len: usize, idx: usize| -> usize {
        chars.get(idx).map(|&(b, _)| b).unwrap_or(trimmed_len)
    };

    if ln == 0 || rn == 0 || ln.saturating_mul(rn) > MAX_CHAR_LCS_CELLS {
        if ln > 0 {
            let s = left.byte_start + l_chars[prefix].0;
            let e = left.byte_start + char_byte_end(&l_chars, left.trimmed.len(), l_end);
            left_out.push((s, e));
        }
        if rn > 0 {
            let s = right.byte_start + r_chars[prefix].0;
            let e = right.byte_start + char_byte_end(&r_chars, right.trimmed.len(), r_end);
            right_out.push((s, e));
        }
        return;
    }

    // Character-level LCS over the trimmed interior
    let stride = rn + 1;
    let mut dp = vec![0u32; (ln + 1) * stride];
    for i in (0..ln).rev() {
        for j in (0..rn).rev() {
            dp[i * stride + j] = if l_chars[prefix + i].1 == r_chars[prefix + j].1 {
                dp[(i + 1) * stride + (j + 1)] + 1
            } else {
                dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
            };
        }
    }

    let mut i = 0usize;
    let mut j = 0usize;
    while i < ln && j < rn {
        if l_chars[prefix + i].1 == r_chars[prefix + j].1 {
            i += 1;
            j += 1;
        } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
            let s = left.byte_start + l_chars[prefix + i].0;
            let e = left.byte_start + char_byte_end(&l_chars, left.trimmed.len(), prefix + i + 1);
            push_or_extend(left_out, (s, e));
            i += 1;
        } else {
            let s = right.byte_start + r_chars[prefix + j].0;
            let e = right.byte_start + char_byte_end(&r_chars, right.trimmed.len(), prefix + j + 1);
            push_or_extend(right_out, (s, e));
            j += 1;
        }
    }
    while i < ln {
        let s = left.byte_start + l_chars[prefix + i].0;
        let e = left.byte_start + char_byte_end(&l_chars, left.trimmed.len(), prefix + i + 1);
        push_or_extend(left_out, (s, e));
        i += 1;
    }
    while j < rn {
        let s = right.byte_start + r_chars[prefix + j].0;
        let e = right.byte_start + char_byte_end(&r_chars, right.trimmed.len(), prefix + j + 1);
        push_or_extend(right_out, (s, e));
        j += 1;
    }
}

fn push_or_extend(ranges: &mut Vec<(usize, usize)>, next: (usize, usize)) {
    if next.0 >= next.1 {
        return;
    }
    if let Some(last) = ranges.last_mut() {
        if last.1 >= next.0 {
            last.1 = last.1.max(next.1);
            return;
        }
    }
    ranges.push(next);
}

fn merge_ranges(ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    let mut out = Vec::with_capacity(ranges.len());
    for r in ranges {
        push_or_extend(&mut out, r);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_documents_have_no_diffs() {
        let (l, r) = compute_two_pane_diff("alpha\nbeta\ngamma", "alpha\nbeta\ngamma");
        assert_eq!(l.diff_line_count, 0);
        assert_eq!(r.diff_line_count, 0);
        assert!(l.lines.iter().all(|&k| k == LineDiffKind::Equal));
        assert!(r.lines.iter().all(|&k| k == LineDiffKind::Equal));
        assert!(l.inline_byte_ranges.is_empty());
        assert!(r.inline_byte_ranges.is_empty());
    }

    #[test]
    fn editing_until_matching_clears_diff_colors() {
        let left = "line1\nhello world\nline3";
        let right_before = "line1\nhello rust\nline3";
        let (l1, r1) = compute_two_pane_diff(left, right_before);
        assert_eq!(l1.lines, vec![LineDiffKind::Equal, LineDiffKind::Modified, LineDiffKind::Equal]);
        assert_eq!(r1.lines, vec![LineDiffKind::Equal, LineDiffKind::Modified, LineDiffKind::Equal]);
        assert_eq!(l1.diff_line_count, 1);
        assert_eq!(r1.diff_line_count, 1);
        assert!(!l1.inline_byte_ranges.is_empty());
        assert!(!r1.inline_byte_ranges.is_empty());

        // Check inline slice points specifically to the changed characters ("world" vs "rust")
        let l_changed: String = l1
            .inline_byte_ranges
            .iter()
            .map(|&(s, e)| &left[s..e])
            .collect();
        let r_changed: String = r1
            .inline_byte_ranges
            .iter()
            .map(|&(s, e)| &right_before[s..e])
            .collect();
        assert_eq!(l_changed, "wold"); // 'r' is shared between "world" and "rust"
        assert_eq!(r_changed, "ust");

        // Now edit right to match left: all diff highlights must vanish
        let (l2, r2) = compute_two_pane_diff(left, left);
        assert_eq!(l2.diff_line_count, 0);
        assert_eq!(r2.diff_line_count, 0);
        assert!(l2.inline_byte_ranges.is_empty());
        assert!(r2.inline_byte_ranges.is_empty());
    }

    #[test]
    fn added_and_removed_lines_are_classified_accurately() {
        let left = "a\nremoved\nb";
        let right = "a\nb\nadded";
        let (l, r) = compute_two_pane_diff(left, right);
        assert_eq!(l.lines, vec![LineDiffKind::Equal, LineDiffKind::Removed, LineDiffKind::Equal]);
        assert_eq!(r.lines, vec![LineDiffKind::Equal, LineDiffKind::Equal, LineDiffKind::Added]);
    }

    #[test]
    fn utf8_japanese_inline_diff_produces_valid_byte_boundaries() {
        let left = "今日は晴れです";
        let right = "今日は雨です";
        let (l, r) = compute_two_pane_diff(left, right);
        assert_eq!(l.lines, vec![LineDiffKind::Modified]);
        assert_eq!(r.lines, vec![LineDiffKind::Modified]);
        let l_slices: Vec<&str> = l.inline_byte_ranges.iter().map(|&(s, e)| &left[s..e]).collect();
        let r_slices: Vec<&str> = r.inline_byte_ranges.iter().map(|&(s, e)| &right[s..e]).collect();
        assert_eq!(l_slices, vec!["晴れ"]);
        assert_eq!(r_slices, vec!["雨"]);
    }

    #[test]
    fn multi_pane_diffs_compare_each_pane_against_first_pane() {
        let diffs = compute_multi_pane_diffs(&["a\nb", "a\nb", "a\nc"]);
        assert_eq!(diffs.len(), 3);
        assert_eq!(diffs[0].diff_line_count, 1);
        assert_eq!(diffs[1].diff_line_count, 0);
        assert_eq!(diffs[2].diff_line_count, 1);
    }

    #[test]
    fn crlf_vs_lf_same_content_is_treated_as_equal() {
        let (l, r) = compute_two_pane_diff("a\r\nb\r\n", "a\nb\n");
        assert_eq!(l.diff_line_count, 0);
        assert_eq!(r.diff_line_count, 0);
    }

    #[test]
    fn line_alignment_maps_matching_lines_across_inserted_block() {
        let left = "h0\nh1\nbody1\nbody2\nbody3";
        let right = "h0\nh1\nins1\nins2\nins3\nins4\nbody1\nbody2\nbody3";
        let (_l, _r, align) = compute_two_pane_diff_with_alignment(left, right);

        // Matching lines align directly even across the 4-line insertion
        assert!((align.map_left_to_right(0.0) - 0.0).abs() < 1e-4);
        assert!((align.map_left_to_right(1.0) - 1.0).abs() < 1e-4);
        assert!((align.map_left_to_right(2.0) - 6.0).abs() < 1e-4);
        assert!((align.map_left_to_right(4.0) - 8.0).abs() < 1e-4);

        // Inverse mapping maps right line 6 back to left line 2, and middle of insertion smoothly
        assert!((align.map_right_to_left(6.0) - 2.0).abs() < 1e-4);
        let mid = align.map_right_to_left(3.5);
        assert!(mid > 1.0 && mid < 2.0, "expected midpoint between 1 and 2, got {mid}");
    }

    #[test]
    fn multi_pane_line_mapping_bridges_two_non_base_panes() {
        let base = "a\nb\nc";
        let p1 = "a\nx\ny\nb\nc"; // b is at line 3
        let p2 = "a\nb\nz\nc"; // b is at line 1, c is at line 3
        let (_diffs, alignments) = compute_multi_pane_diffs_with_alignments(&[base, p1, p2]);
        // Line 3 in p1 ('b') maps via base (line 1) to line 1 in p2 ('b')
        let mapped_b = map_line_pos_between_panes(&alignments, 1, 2, 3.0);
        assert!((mapped_b - 1.0).abs() < 1e-4);
        // Line 4 in p1 ('c') maps via base (line 2) to line 3 in p2 ('c')
        let mapped_c = map_line_pos_between_panes(&alignments, 1, 2, 4.0);
        assert!((mapped_c - 3.0).abs() < 1e-4);
    }

    #[test]
    fn scroll_y_and_line_pos_round_trip_with_variable_line_heights() {
        // Line 0: y=40..60 (height 20), Line 1: y=60..120 (wrapped, height 60), Line 2: y=120..140
        let line_ys = vec![40.0, 60.0, 120.0];
        let bottom = 140.0;
        let max_scroll = 200.0;

        // Halfway through wrapped line 1 (y = 90) -> line_pos = 1.5
        let lp = scroll_y_to_line_pos(90.0, &line_ys, bottom);
        assert!((lp - 1.5).abs() < 1e-4);

        let y_back = line_pos_to_scroll_y(lp, &line_ys, bottom, max_scroll);
        assert!((y_back - 90.0).abs() < 1e-4);
    }
}
