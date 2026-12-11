use std::fmt::Debug;
use std::io;
use std::num::NonZeroUsize;
use std::ops::Range;

use crate::action::CollapseScope;
use crate::rendering::StyledSegment;
use crate::search::{InvertedPairedDelimeters, SearchMatchHighlighter};

// Misc. notes:
//
// Maybe want:
//    LineRef::is_wrap_continuation(&self) -> bool
// or Document::line_number_for_break(&self, &LineRef) -> Option<usize>
//
// TextDocument has `LineWrapping`; JsonDocument/SexpDocument might `ContainerWrapping`?,
// and a `ContainerWrapping` can have a `LineWrapping` inside it.

#[derive(Copy, Clone, Debug)]
pub enum WriteOp {
    Yank,
    Print,
}

impl std::fmt::Display for WriteOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteOp::Yank => write!(f, "yank"),
            WriteOp::Print => write!(f, "print"),
        }
    }
}

pub trait Document {
    // `Ord` implementation for `ScreenLine` may panic if we accidentally compare
    // values before/after a resize.
    type ScreenLine: Clone + Eq + Ord + Debug;
    type Cursor: Clone + Ord + Debug;

    fn new() -> Self;
    fn width(&self) -> usize;
    fn resize(&mut self, new_width: NonZeroUsize);

    fn append(&mut self, data: &[u8]);
    fn eof(&mut self);

    // Someday: This initialization is clumsy, but we need to know how
    // many lines there are before we know how much space we'll have...
    fn top_screen_line_and_cursor(&self) -> Option<(Self::ScreenLine, Self::Cursor)>;
    fn bottom_screen_line_and_cursor(&self) -> Option<(Self::ScreenLine, Self::Cursor)>;
    fn first_visible_cursor_at_or_before_line_number(
        &self,
        line_number: NonZeroUsize,
    ) -> Option<Self::Cursor>;

    fn next_screen_line(&self, screen_line: &Self::ScreenLine) -> Option<Self::ScreenLine>;

    fn prev_screen_line(&self, screen_line: &Self::ScreenLine) -> Option<Self::ScreenLine>;

    // 1-indexed
    fn line_number(&self, screen_line: &Self::ScreenLine) -> usize;
    fn num_lines(&self) -> usize;

    // Someday: Why aren't these methods on a ScreenLine trait? Do they need to take
    // in a Document?
    fn is_wrapped_line(&self, screen_line: &Self::ScreenLine) -> bool;
    fn is_start_of_wrapped_line(&self, screen_line: &Self::ScreenLine) -> bool;
    fn is_end_of_wrapped_line(&self, screen_line: &Self::ScreenLine) -> bool;
    fn is_after_start_of_wrapped_line(&self, screen_line: &Self::ScreenLine) -> bool;
    fn is_before_end_of_wrapped_line(&self, screen_line: &Self::ScreenLine) -> bool;

    fn is_first_screen_line_of_document(&self, screen_line: &Self::ScreenLine) -> bool {
        self.line_number(screen_line) == 1
            && (!self.is_wrapped_line(screen_line) || self.is_start_of_wrapped_line(screen_line))
    }

    // Returns the range of a cursor in "screen" space, as a start and end `ScreenLine`, along with how
    // many `ScreenLine`s the `Cursor` takes up. In the vast majority of cases, when no wrapping is
    // necessary, `start` will equal `end`, and `num_screen_lines` will be 1.
    fn cursor_range(&self, cursor: &Self::Cursor) -> ContentRange<Self::ScreenLine>;

    fn does_screen_line_intersect_cursor(
        &self,
        screen_line: &Self::ScreenLine,
        cursor: &Self::Cursor,
    ) -> bool {
        let ContentRange { start, end, .. } = self.cursor_range(cursor);
        start <= *screen_line && *screen_line <= end
    }

    fn center_of_content_range(
        &self,
        content_range: &ContentRange<Self::ScreenLine>,
    ) -> Self::ScreenLine {
        let mut diff = (content_range.num_screen_lines - 1) / 2;
        let mut screen_line = content_range.start.clone();
        while diff > 0 {
            screen_line = self
                .next_screen_line(&screen_line)
                .expect("must be `ScreenLine`s between start and end of `ContentRange`");
            diff -= 1;
        }
        screen_line
    }

    // If a `Document` supports multiple focused nodes within a single `ScreenLine`, then it
    // should return a new cursor with similar horizontal positioning as `prev_cursor`.
    fn convert_screen_line_to_cursor(
        &self,
        screen_line: Self::ScreenLine,
        prev_cursor: &Self::Cursor,
    ) -> Self::Cursor;

    fn diff_screen_lines(&self, a: &Self::ScreenLine, b: &Self::ScreenLine) -> usize {
        debug_assert!(a >= b);
        let mut diff = 0;
        let mut t = a.clone();
        while t != *b {
            t = self
                .prev_screen_line(&t)
                .expect("a >= b, but never found b before a");
            diff += 1;
        }
        diff
    }

    // Computes a bounded diff between screen lines, for when we only care about the
    // exact diff if it's smaller enough. If `diff_screen_lines(a, b)` would return more
    // than `max`, this will return `None` instead.
    fn diff_screen_lines_bounded(
        &self,
        a: &Self::ScreenLine,
        b: &Self::ScreenLine,
        max: usize,
    ) -> Option<usize> {
        debug_assert!(a >= b);
        let mut diff = 0;
        let mut t = a.clone();
        while t != *b {
            t = self
                .prev_screen_line(&t)
                .expect("a >= b, but never found b before a");
            diff += 1;
            if diff > max {
                return None;
            }
        }
        Some(diff)
    }

    // Actions

    fn move_cursor_down(&mut self, lines: usize, cursor: &Self::Cursor) -> Option<Self::Cursor>;
    fn move_cursor_up(&mut self, lines: usize, cursor: &Self::Cursor) -> Option<Self::Cursor>;
    fn expand_or_move_cursor_right_or_down(
        &mut self,
        cursor: &Self::Cursor,
    ) -> Option<Self::Cursor>;
    fn collapse_or_move_cursor_left_or_up(&mut self, cursor: &Self::Cursor)
        -> Option<Self::Cursor>;
    fn move_cursor_left_or_up_without_collapsing(
        &mut self,
        cursor: &Self::Cursor,
    ) -> Option<Self::Cursor>;

    fn move_cursor_to_first_sibling(&mut self, cursor: &Self::Cursor) -> Option<Self::Cursor>;
    fn move_cursor_to_last_sibling(&mut self, cursor: &Self::Cursor) -> Option<Self::Cursor>;

    fn move_cursor_to_next_sibling_or_down(
        &mut self,
        cursor: &Self::Cursor,
    ) -> Option<Self::Cursor>;

    fn move_cursor_to_prev_sibling_or_up(&mut self, cursor: &Self::Cursor) -> Option<Self::Cursor>;

    fn clear_adjacent_sibling_nav_state(&mut self);

    fn move_cursor_to_next_indentation_change(
        &mut self,
        cursor: &Self::Cursor,
    ) -> Option<Self::Cursor>;

    fn move_cursor_to_prev_indentation_change(
        &mut self,
        cursor: &Self::Cursor,
    ) -> Option<Self::Cursor>;

    fn collapse_node(
        &mut self,
        cursor: &Self::Cursor,
        scope: CollapseScope,
        levels: Option<NonZeroUsize>,
    ) -> Option<Self::Cursor>;

    fn expand_node(
        &mut self,
        cursor: &Self::Cursor,
        scope: CollapseScope,
        levels: Option<NonZeroUsize>,
    ) -> Option<Self::Cursor>;

    fn collapse_more(
        &mut self,
        cursor: &Self::Cursor,
        scope: CollapseScope,
        levels: NonZeroUsize,
    ) -> Option<Self::Cursor>;

    fn expand_more(
        &mut self,
        cursor: &Self::Cursor,
        scope: CollapseScope,
        levels: NonZeroUsize,
    ) -> Option<Self::Cursor>;

    fn path_to_cursor(&self, cursor: &Self::Cursor) -> Option<String>;

    // Search

    fn get_search_input_under_cursor(&self, cursor: &Self::Cursor) -> Option<String>;

    fn inverted_paired_delimiters_for_search_input() -> InvertedPairedDelimeters {
        InvertedPairedDelimeters {
            square_brackets: false,
            curly_braces: false,
            parentheses: false,
        }
    }

    // Someday: This is also used for printing...
    fn raw_bytes_for_searching(&self) -> &[u8];
    fn raw_byte_range_of_cursor(&self, cursor: &Self::Cursor) -> Range<usize>;

    /// This should return the cursor that is closest to the given index. It does not
    /// have to be visible.
    fn raw_byte_index_to_cursor(&self, index: usize) -> Self::Cursor;

    /// This should return the screen line that contains the given index (possibly as
    /// part of a collapsed node in that screen line though).
    fn raw_byte_index_to_visible_screen_line(&self, index: usize) -> Self::ScreenLine;

    fn is_raw_byte_range_visible(&self, range: Range<usize>) -> bool;

    fn raw_byte_range_to_visible_content_range(
        &self,
        range: Range<usize>,
    ) -> ContentRange<Self::ScreenLine> {
        // We normally want the last byte of the range (i.e. `end - 1`), but we can have empty
        // ranges, so in that case we'll use the start for both. We can also have an empty
        // range at the start of the doc, hence the saturating sub.
        let end_index = usize::max(range.start, range.end.saturating_sub(1));

        let start = self.raw_byte_index_to_visible_screen_line(range.start);
        let end = self.raw_byte_index_to_visible_screen_line(end_index);
        let num_screen_lines = self.diff_screen_lines(&end, &start) + 1;

        ContentRange {
            start,
            end,
            num_screen_lines,
        }
    }

    /// If the given cursor is hidden because it is collapsed, returns the first
    /// visible cursor before it. If the given cursor is visible, it just returns it.
    fn closest_visible_cursor(&self, cursor: &Self::Cursor) -> Self::Cursor;

    fn raw_byte_index_to_visible_cursor(&self, index: usize) -> Self::Cursor {
        self.closest_visible_cursor(&self.raw_byte_index_to_cursor(index))
    }

    // Various write operations

    type WriteTarget;

    fn validate_write_target(
        &self,
        cursor: &Self::Cursor,
        op: WriteOp,
        target_ch: char,
    ) -> Result<Self::WriteTarget, String>;

    fn write_target<W: io::Write>(
        &self,
        output: W,
        op: WriteOp,
        target: Self::WriteTarget,
    ) -> io::Result<()>;

    fn write_to_file<W: io::Write + 'static>(
        &mut self,
        filename: String,
        file: W,
    ) -> io::Result<()>;
    fn write_additional_data_to_files(&mut self) -> Vec<(String, io::Error)>;

    // Rendering

    // Soon: Uncomment this.
    // #[cfg(test)]
    fn debug_text_content(&self, screen_line: &Self::ScreenLine, cursor: &Self::Cursor) -> Vec<u8>;

    fn render_screen_line(
        &self,
        screen_line: &Self::ScreenLine,
        cursor: &Self::Cursor,
        match_highlighter: &mut SearchMatchHighlighter<'_>,
    ) -> Option<Vec<StyledSegment>>;
}

#[derive(Debug)]
pub struct ContentRange<SL: Debug> {
    pub start: SL,
    pub end: SL,
    pub num_screen_lines: usize,
}
