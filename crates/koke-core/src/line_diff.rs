//! Line alignment between a saved file and an edited copy of it.

use std::collections::BTreeMap;

/// The most lines-of-`saved` times lines-of-`edited` that the changed middle of a file may
/// span before alignment gives up on it.
const MAX_ALIGNED_CELLS: usize = 1 << 22;

/// Maps each 1-based line of `saved` that `edited` keeps unchanged to its 1-based line in
/// `edited`, the way a line-based diff such as Git's pairs them.
///
/// Lines are split as [`str::lines`] splits them, so `\n` and `\r\n` endings compare equal.
/// When the changed region between the common first and last lines is too large to align, only
/// those common lines are mapped.
#[must_use]
pub fn remap_unchanged_lines(saved: &str, edited: &str) -> BTreeMap<usize, usize> {
    let saved: Vec<&str> = saved.lines().collect();
    let edited: Vec<&str> = edited.lines().collect();
    let prefix = saved
        .iter()
        .zip(&edited)
        .take_while(|(old, new)| old == new)
        .count();
    let suffix = saved[prefix..]
        .iter()
        .rev()
        .zip(edited[prefix..].iter().rev())
        .take_while(|(old, new)| old == new)
        .count();
    let saved_middle = &saved[prefix..saved.len() - suffix];
    let edited_middle = &edited[prefix..edited.len() - suffix];
    let saved_suffix_start = prefix + saved_middle.len();
    let edited_suffix_start = prefix + edited_middle.len();
    (0..prefix)
        .map(|index| (index, index))
        .chain(
            common_subsequence(saved_middle, edited_middle)
                .into_iter()
                .map(|(old, new)| (prefix + old, prefix + new)),
        )
        .chain((0..suffix).map(|index| (saved_suffix_start + index, edited_suffix_start + index)))
        .map(|(old, new)| (old + 1, new + 1))
        .collect()
}

/// Index pairs of a longest common subsequence of `old` and `new`, in order. Empty when the
/// dynamic-programming table would exceed [`MAX_ALIGNED_CELLS`].
fn common_subsequence(old: &[&str], new: &[&str]) -> Vec<(usize, usize)> {
    if old.is_empty() || new.is_empty() || old.len().saturating_mul(new.len()) > MAX_ALIGNED_CELLS {
        return Vec::new();
    }
    // `suffix_lengths[i * width + j]` is the length of a longest common subsequence of
    // `old[i..]` and `new[j..]`.
    let width = new.len() + 1;
    let mut suffix_lengths = vec![0_u32; (old.len() + 1) * width];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            suffix_lengths[i * width + j] = if old[i] == new[j] {
                suffix_lengths[(i + 1) * width + j + 1] + 1
            } else {
                suffix_lengths[(i + 1) * width + j].max(suffix_lengths[i * width + j + 1])
            };
        }
    }
    let mut pairs = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < old.len() && j < new.len() {
        if old[i] == new[j] {
            pairs.push((i, j));
            i += 1;
            j += 1;
        } else if suffix_lengths[(i + 1) * width + j] >= suffix_lengths[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(saved: &str, edited: &str) -> Vec<(usize, usize)> {
        remap_unchanged_lines(saved, edited).into_iter().collect()
    }

    #[test]
    fn identical_text_maps_every_line_to_itself() {
        assert_eq!(pairs("a\nb\nc\n", "a\nb\nc\n"), [(1, 1), (2, 2), (3, 3)]);
    }

    #[test]
    fn lines_inserted_above_shift_the_lines_below() {
        assert_eq!(
            pairs("a\nb\nc\n", "new\n\na\nb\nc\n"),
            [(1, 3), (2, 4), (3, 5)]
        );
        assert_eq!(
            pairs("a\nb\nc\n", "a\nnew\nb\nc\n"),
            [(1, 1), (2, 3), (3, 4)]
        );
    }

    #[test]
    fn lines_deleted_above_shift_the_lines_below_up() {
        assert_eq!(pairs("a\nb\nc\nd\n", "c\nd\n"), [(3, 1), (4, 2)]);
        assert_eq!(pairs("a\nb\nc\nd\n", "a\nd\n"), [(1, 1), (4, 2)]);
    }

    #[test]
    fn an_edited_line_is_unmapped_and_its_neighbors_keep_their_place() {
        assert_eq!(pairs("a\nb\nc\n", "a\nB\nc\n"), [(1, 1), (3, 3)]);
    }

    #[test]
    fn edits_in_several_places_keep_every_unchanged_line_between_them() {
        assert_eq!(
            pairs("a\nb\nc\nd\ne\n", "top\na\nb\nC\nd\ne\nend\n"),
            [(1, 2), (2, 3), (4, 5), (5, 6)]
        );
    }

    #[test]
    fn repeated_lines_pair_in_order() {
        assert_eq!(pairs("x\nx\ny\n", "y\nx\nx\ny\n"), [(1, 2), (2, 3), (3, 4)]);
    }

    #[test]
    fn crlf_and_lf_endings_and_a_missing_final_newline_compare_equal() {
        assert_eq!(pairs("a\r\nb\r\n", "new\na\nb"), [(1, 2), (2, 3)]);
    }

    #[test]
    fn a_middle_too_large_to_align_keeps_only_the_common_ends() {
        let middle = (0..3000).map(|n| n.to_string() + "\n").collect::<String>();
        let saved = format!("head\n{middle}tail\n");
        let edited = format!("head\nnew\n{middle}new\ntail\n");
        assert_eq!(pairs(&saved, &edited), [(1, 1), (3002, 3004)]);
    }

    #[test]
    fn empty_text_maps_nothing() {
        assert_eq!(pairs("", "a\n"), []);
        assert_eq!(pairs("a\n", ""), []);
    }
}
