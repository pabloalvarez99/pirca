//! Line differences between two texts, in the unified format that `patch` and `git apply` read.
//!
//! The edit script comes from Myers' algorithm ("An O(ND) Difference Algorithm and Its
//! Variations", 1986): it finds a shortest sequence of deleted and inserted lines by advancing,
//! for each number of edits D, the furthest point reachable on every diagonal of the edit graph.

/// One step of an edit script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    /// The line is in both texts.
    Keep,
    /// The line is only in the old text.
    Delete,
    /// The line is only in the new text.
    Insert,
}

/// The search keeps one row of positions per edit, so memory grows with the square of the
/// number of edits. Past this many, the texts have little in common and the answer is to
/// replace one with the other.
const MAX_EDITS: usize = 2000;

/// A shortest list of edits that turns `old` into `new`.
pub fn edits<T: PartialEq>(old: &[T], new: &[T]) -> Vec<Edit> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let (old_rest, new_rest) = (&old[prefix..], &new[prefix..]);
    let suffix = old_rest
        .iter()
        .rev()
        .zip(new_rest.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (old_mid, new_mid) = (
        &old_rest[..old_rest.len() - suffix],
        &new_rest[..new_rest.len() - suffix],
    );

    let mut script = vec![Edit::Keep; prefix];
    script.extend(middle(old_mid, new_mid));
    script.extend(std::iter::repeat_n(Edit::Keep, suffix));
    script
}

fn middle<T: PartialEq>(old: &[T], new: &[T]) -> Vec<Edit> {
    let (n, m) = (old.len() as isize, new.len() as isize);
    let replace_all = || {
        std::iter::repeat_n(Edit::Delete, old.len())
            .chain(std::iter::repeat_n(Edit::Insert, new.len()))
            .collect()
    };
    if n == 0 || m == 0 {
        return replace_all();
    }
    // furthest[k + offset] is the largest x reached on diagonal k, where k = x - y.
    let limit = ((n + m) as usize).min(MAX_EDITS) as isize;
    let offset = limit + 1;
    let mut furthest = vec![0isize; (2 * limit + 3) as usize];
    // rows[d] holds the diagonals -(d-1)..=(d-1) as they were before the pass for d edits.
    let mut rows: Vec<Vec<u32>> = Vec::new();
    let mut found = None;
    'search: for d in 0..=limit {
        let low = (offset - (d - 1)).max(0) as usize;
        rows.push(if d == 0 {
            Vec::new()
        } else {
            furthest[low..=(offset + d - 1) as usize]
                .iter()
                .map(|x| *x as u32)
                .collect()
        });
        for k in (-d..=d).step_by(2) {
            let down = k == -d
                || (k != d
                    && furthest[(k - 1 + offset) as usize] < furthest[(k + 1 + offset) as usize]);
            let mut x = if down {
                furthest[(k + 1 + offset) as usize]
            } else {
                furthest[(k - 1 + offset) as usize] + 1
            };
            let mut y = x - k;
            while x < n && y < m && old[x as usize] == new[y as usize] {
                x += 1;
                y += 1;
            }
            furthest[(k + offset) as usize] = x;
            if x >= n && y >= m {
                found = Some(d);
                break 'search;
            }
        }
    }
    let Some(total) = found else {
        return replace_all();
    };

    // Walk back from the end, one edit per row, to recover the path.
    let mut reversed = Vec::with_capacity((n + m) as usize);
    let (mut x, mut y) = (n, m);
    for d in (1..=total).rev() {
        let row = &rows[d as usize];
        let at = |k: isize| row[(k + d - 1) as usize] as isize;
        let k = x - y;
        let down = k == -d || (k != d && at(k - 1) < at(k + 1));
        let previous_k = if down { k + 1 } else { k - 1 };
        let previous_x = at(previous_k);
        let previous_y = previous_x - previous_k;
        while x > previous_x && y > previous_y {
            reversed.push(Edit::Keep);
            x -= 1;
            y -= 1;
        }
        if down {
            reversed.push(Edit::Insert);
            y -= 1;
        } else {
            reversed.push(Edit::Delete);
            x -= 1;
        }
    }
    reversed.extend(std::iter::repeat_n(Edit::Keep, x as usize));
    reversed.reverse();
    reversed
}

/// Splits a text into lines, each with its line ending.
pub fn lines(text: &[u8]) -> Vec<&[u8]> {
    text.split_inclusive(|byte| *byte == b'\n').collect()
}

/// Whether bytes look like text a person would read as lines, by the test `git` uses: no NUL
/// byte near the start.
pub fn is_text(bytes: &[u8]) -> bool {
    !bytes[..bytes.len().min(8000)].contains(&0)
}

/// The body of a unified diff between two texts: hunks with `context` lines around each change.
/// Empty when the texts are equal. `paint` wraps each line for display and gets its first byte.
pub fn unified(
    old: &[u8],
    new: &[u8],
    context: usize,
    paint: &dyn Fn(u8, &str) -> String,
) -> String {
    let (old_lines, new_lines) = (lines(old), lines(new));
    let script = edits(&old_lines, &new_lines);

    // The position in each text before every edit.
    let mut at = Vec::with_capacity(script.len() + 1);
    let (mut i, mut j) = (0usize, 0usize);
    for edit in &script {
        at.push((i, j));
        match edit {
            Edit::Keep => (i, j) = (i + 1, j + 1),
            Edit::Delete => i += 1,
            Edit::Insert => j += 1,
        }
    }
    at.push((i, j));

    let mut out = String::new();
    let mut index = 0;
    while let Some(first) = script[index..]
        .iter()
        .position(|edit| *edit != Edit::Keep)
        .map(|found| found + index)
    {
        // A hunk runs until the changes are followed by more than twice the context of
        // unchanged lines, so that two hunks never show the same line.
        let start = first.saturating_sub(context);
        let mut end = first + 1;
        let mut quiet = 0;
        let mut scan = first + 1;
        while scan < script.len() && quiet <= 2 * context {
            if script[scan] == Edit::Keep {
                quiet += 1;
            } else {
                quiet = 0;
                end = scan + 1;
            }
            scan += 1;
        }
        let end = (end + context).min(script.len());

        let (old_start, new_start) = at[start];
        let (old_count, new_count) = (at[end].0 - old_start, at[end].1 - new_start);
        // A range of no lines is written with the line before it, as `diff` does.
        let shown = |start: usize, count: usize| {
            if count == 0 {
                format!("{start},0")
            } else if count == 1 {
                format!("{}", start + 1)
            } else {
                format!("{},{count}", start + 1)
            }
        };
        out.push_str(&paint(
            b'@',
            &format!(
                "@@ -{} +{} @@",
                shown(old_start, old_count),
                shown(new_start, new_count)
            ),
        ));
        out.push('\n');
        for (edit, (i, j)) in script[start..end].iter().zip(&at[start..end]) {
            let (sign, line) = match edit {
                Edit::Keep => (b' ', old_lines[*i]),
                Edit::Delete => (b'-', old_lines[*i]),
                Edit::Insert => (b'+', new_lines[*j]),
            };
            let text = String::from_utf8_lossy(line);
            let body = text.strip_suffix('\n').unwrap_or(&text);
            out.push_str(&paint(sign, &format!("{}{body}", sign as char)));
            out.push('\n');
            if !text.ends_with('\n') {
                out.push_str("\\ No newline at end of file\n");
            }
        }
        index = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply<T: Clone>(old: &[T], new: &[T], script: &[Edit]) -> Vec<T> {
        let (mut i, mut j) = (0, 0);
        let mut out = Vec::new();
        for edit in script {
            match edit {
                Edit::Keep => {
                    out.push(old[i].clone());
                    i += 1;
                    j += 1;
                }
                Edit::Delete => i += 1,
                Edit::Insert => {
                    out.push(new[j].clone());
                    j += 1;
                }
            }
        }
        assert_eq!(
            (i, j),
            (old.len(), new.len()),
            "the script covers both texts"
        );
        out
    }

    fn cost(script: &[Edit]) -> usize {
        script.iter().filter(|edit| **edit != Edit::Keep).count()
    }

    /// The length of the longest common subsequence, by the textbook table.
    fn lcs(a: &[u8], b: &[u8]) -> usize {
        let mut table = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for i in 0..a.len() {
            for j in 0..b.len() {
                table[i + 1][j + 1] = if a[i] == b[j] {
                    table[i][j] + 1
                } else {
                    table[i][j + 1].max(table[i + 1][j])
                };
            }
        }
        table[a.len()][b.len()]
    }

    #[test]
    fn the_paper_example_needs_five_edits() {
        let (old, new) = (b"ABCABBA", b"CBABAC");
        let script = edits(old, new);
        assert_eq!(apply(old, new, &script), new);
        assert_eq!(cost(&script), 5);
    }

    #[test]
    fn scripts_are_correct_and_shortest_on_random_inputs() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % bound
        };
        for _ in 0..500 {
            let alphabet = 1 + next(4);
            let old: Vec<u8> = (0..next(24)).map(|_| next(alphabet) as u8).collect();
            let new: Vec<u8> = (0..next(24)).map(|_| next(alphabet) as u8).collect();
            let script = edits(&old, &new);
            assert_eq!(apply(&old, &new, &script), new, "{old:?} -> {new:?}");
            assert_eq!(
                cost(&script),
                old.len() + new.len() - 2 * lcs(&old, &new),
                "{old:?} -> {new:?}"
            );
        }
    }

    #[test]
    fn edge_cases() {
        assert!(edits::<u8>(&[], &[]).is_empty());
        assert_eq!(edits(b"", b"ab"), [Edit::Insert, Edit::Insert]);
        assert_eq!(edits(b"ab", b""), [Edit::Delete, Edit::Delete]);
        assert_eq!(edits(b"same", b"same"), [Edit::Keep; 4]);
    }

    #[test]
    fn texts_with_almost_nothing_in_common_are_replaced() {
        let old: Vec<u32> = (0..3000).collect();
        let new: Vec<u32> = (10_000..13_000).collect();
        let script = edits(&old, &new);
        assert_eq!(apply(&old, &new, &script), new);
    }

    fn plain(_: u8, line: &str) -> String {
        line.to_string()
    }

    #[test]
    fn a_change_in_the_middle_gets_three_lines_of_context() {
        let old = b"1\n2\n3\n4\n5\n6\n7\n8\n9\n";
        let new = b"1\n2\n3\n4\nfive\n6\n7\n8\n9\n";
        assert_eq!(
            unified(old, new, 3, &plain),
            "@@ -2,7 +2,7 @@\n 2\n 3\n 4\n-5\n+five\n 6\n 7\n 8\n"
        );
    }

    #[test]
    fn distant_changes_get_separate_hunks_and_near_ones_share_one() {
        let old: String = (1..=30).map(|n| format!("{n}\n")).collect();
        let far = old
            .replace("\n3\n", "\nthree\n")
            .replace("\n27\n", "\ntwenty-seven\n");
        assert_eq!(
            unified(old.as_bytes(), far.as_bytes(), 3, &plain)
                .matches("@@ -")
                .count(),
            2
        );
        let near = old
            .replace("\n3\n", "\nthree\n")
            .replace("\n8\n", "\neight\n");
        assert_eq!(
            unified(old.as_bytes(), near.as_bytes(), 3, &plain)
                .matches("@@ -")
                .count(),
            1
        );
    }

    #[test]
    fn an_added_file_and_a_missing_final_newline() {
        assert_eq!(
            unified(b"", b"a\nb\n", 3, &plain),
            "@@ -0,0 +1,2 @@\n+a\n+b\n"
        );
        assert_eq!(
            unified(b"a\n", b"a\nb", 3, &plain),
            "@@ -1 +1,2 @@\n a\n+b\n\\ No newline at end of file\n"
        );
        assert_eq!(unified(b"same\n", b"same\n", 3, &plain), "");
    }

    #[test]
    fn binary_is_told_apart_from_text() {
        assert!(is_text(b"fn main() {}\n"));
        assert!(is_text("año\n".as_bytes()));
        assert!(!is_text(b"\x7fELF\x02\x01\x01\0"));
    }
}
