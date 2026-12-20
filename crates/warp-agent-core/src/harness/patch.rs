//! Pure hunk-to-patch conversion for tool results that carry before/after
//! text instead of unified diff text (dsh's `write`, `edit` and `apply_patch`
//! results do).
//!
//! Copied from `warpui-kit-diff`'s `src/document.rs` (`HunkText` and
//! `patch_from_hunks`), the warp-suite kit at `kits/warpui-kit-diff`:
//!
//! ```text
//! MIT License
//!
//! Copyright (c) 2026 Engin Kırmacı
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.
//! ```
//!
//! It is kept here because `warpui-kit-diff` links the desktop UI stack
//! unconditionally and the headless core cannot depend on it. The app still
//! draws the resulting patch through the kit's one renderer; when the kit
//! exposes its pure half separately this module collapses back to a re-export.

use similar::{ChangeTag, TextDiff};

/// One applied change a tool reports as text: the file it touched and the
/// before/after text of one hunk, context included. `old` is `None` for a pure
/// insertion or a file the call created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HunkText<'a> {
    pub path: &'a str,
    pub old: Option<&'a str>,
    pub new: &'a str,
}

/// Build a unified patch from hunks a tool reports as text pairs.
///
/// Some backends carry an applied change as the before/after text of each hunk
/// instead of patch text, so a chat that only renders patches would show
/// nothing for them. Re-diffing each pair into the unified form the renderer's
/// parser reads keeps one renderer for git patches and tool hunks alike.
///
/// Consecutive hunks for one path share a file header. The carrier has no file
/// offsets, so a path's hunks number from 1 and each following hunk continues
/// where the previous one ended: the numbers order the rows inside the change,
/// they are not the file's real line numbers.
pub fn patch_from_hunks(hunks: &[HunkText<'_>]) -> String {
    let mut patch = String::new();
    let mut index = 0;
    while index < hunks.len() {
        let path = hunks[index].path;
        let first = index;
        while index < hunks.len() && hunks[index].path == path {
            index += 1;
        }
        let group = &hunks[first..index];
        // a lone null-old hunk is a whole created file, not a hunk of one
        let created = group.len() == 1 && group[0].old.is_none();
        // The pair is diffed on line content, so a hunk whose sides only
        // disagree on line endings or trailing whitespace has no change at
        // all. Emitting it would draw two identical rows, one red and one
        // green, for a file that did not move.
        let bodies: Vec<Vec<(char, &str)>> = group
            .iter()
            .map(hunk_body)
            .filter(|body| body.iter().any(|(marker, _)| *marker != ' '))
            .collect();
        if bodies.is_empty() {
            continue;
        }
        if created {
            patch.push_str("--- /dev/null\n");
        } else {
            patch.push_str("--- a/");
            patch.push_str(path);
            patch.push('\n');
        }
        patch.push_str("+++ b/");
        patch.push_str(path);
        patch.push('\n');
        let mut old_start = if created { 0 } else { 1 };
        let mut new_start = 1;
        for body in &bodies {
            let old_count = body.iter().filter(|row| row.0 != '+').count();
            let new_count = body.iter().filter(|row| row.0 != '-').count();
            patch.push_str(&format!(
                "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
            ));
            for &(marker, line) in body {
                patch.push(marker);
                patch.push_str(line);
                patch.push('\n');
            }
            old_start += old_count as u32;
            new_start += new_count as u32;
        }
    }
    patch
}

/// The rows of one hunk as (marker, text) in unified order.
fn hunk_body<'a>(hunk: &HunkText<'a>) -> Vec<(char, &'a str)> {
    let Some(old) = hunk.old else {
        // no before-image: every line of the after-text is an addition
        return hunk.new.lines().map(|line| ('+', line)).collect();
    };
    // Compare line content, not line endings. `from_lines` keeps the
    // terminator on every token, so the same text with `\r\n` on one side and
    // `\n` on the other reads as a delete and an add of identical lines.
    // `lines()` drops the terminator, and with it the stray `\r`.
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = hunk.new.lines().collect();
    TextDiff::from_slices(&old_lines, &new_lines)
        .iter_all_changes()
        .map(|change| {
            let marker = match change.tag() {
                ChangeTag::Delete => '-',
                ChangeTag::Insert => '+',
                ChangeTag::Equal => ' ',
            };
            (marker, change.value())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_created_file_is_one_addition_block() {
        let hunks = [HunkText {
            path: "notes/new.md",
            old: None,
            new: "# hi\nbody\n",
        }];
        let patch = patch_from_hunks(&hunks);
        assert!(
            patch.starts_with("--- /dev/null\n+++ b/notes/new.md\n@@ -0,0 +1,2 @@\n+# hi\n+body\n"),
            "{patch:?}"
        );
    }

    #[test]
    fn consecutive_hunks_of_one_file_share_a_header_and_number_forward() {
        let hunks = [
            HunkText {
                path: "a.rs",
                old: Some("x\n"),
                new: "y\n",
            },
            HunkText {
                path: "a.rs",
                old: Some("p\n"),
                new: "q\n",
            },
        ];
        let patch = patch_from_hunks(&hunks);
        assert!(patch.contains("@@ -1,1 +1,1 @@"), "{patch:?}");
        assert!(patch.contains("@@ -2,1 +2,1 @@"), "{patch:?}");
        assert_eq!(patch.matches("--- a/a.rs").count(), 1, "{patch:?}");
    }

    #[test]
    fn separate_paths_keep_their_own_headers() {
        let hunks = [
            HunkText {
                path: "a.rs",
                old: Some("x\n"),
                new: "y\n",
            },
            HunkText {
                path: "b.rs",
                old: None,
                new: "z\n",
            },
        ];
        let patch = patch_from_hunks(&hunks);
        assert!(patch.contains("--- a/a.rs\n+++ b/a.rs\n"), "{patch:?}");
        assert!(patch.contains("--- /dev/null\n+++ b/b.rs\n"), "{patch:?}");
    }

    #[test]
    fn line_endings_alone_are_no_change() {
        let hunks = [HunkText {
            path: "a.cs",
            old: Some("one\r\ntwo\r\nthree\r\n"),
            new: "one\ntwo\nthree\n",
        }];
        assert_eq!(patch_from_hunks(&hunks), "");
    }

    #[test]
    fn a_real_change_beside_a_line_ending_rewrite_keeps_only_the_change() {
        let hunks = [HunkText {
            path: "a.cs",
            old: Some("one\r\ntwo\r\nthree\r\n"),
            new: "one\nTWO\nthree\n",
        }];
        let patch = patch_from_hunks(&hunks);
        assert!(patch.contains(" one\n-two\n+TWO\n three\n"), "{patch:?}");
    }

    #[test]
    fn a_line_ending_hunk_is_dropped_beside_a_real_one() {
        let hunks = [
            HunkText {
                path: "a.cs",
                old: Some("a\r\nb\r\n"),
                new: "a\nb\n",
            },
            HunkText {
                path: "a.cs",
                old: Some("x\n"),
                new: "y\n",
            },
        ];
        let patch = patch_from_hunks(&hunks);
        assert_eq!(patch.matches("@@ ").count(), 1, "one hunk: {patch:?}");
        assert!(patch.contains("-x\n+y\n"), "{patch:?}");
    }
}
