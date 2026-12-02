use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::ops::Range;

use crate::action::CollapseScope;
use crate::sexp::core::{DocCore, DocumentToken, ListKind, NodeIndex};
use crate::sexp::layout;
use crate::sexp::layout::LogicalLine;

use ocaml_sexplib::tokenizer::{BasicTapeTokenizer, RawTokenTape};
use ocaml_sexplib::Ref;
use wabi_tree::OSBTreeMap;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CollapseState {
    Collapsed,
    Expanded,
}

use CollapseState::*;

pub struct DocState {
    tokenizer: BasicTapeTokenizer,
    pub core: DocCore,
    pub next_top_level_node_index: NodeIndex,
    logical_lines_by_start_index: OSBTreeMap<NodeIndex, LogicalLine>,
    pub collapsible_nodes: BTreeMap<NodeIndex, CollapseState>,
    initial_nested_collapse_state_for_top_level_nodes: InitialNestedCollapseStateForTopLevelNodes,
}

// When streaming in input, if the user deeply collapses all input, then as new top-level
// nodes arrive, they should also be deeply collapsed. And if the user then shallowly
// expands all the top level nodes, then new top-level nodes should appear expanded one
// level, then deeply collapsed after that, as if they had been present all along.
//
// To achieve this, we don't need to remember every call to `set_collapse_state`, but can
// just maintain the desired deep collapsed state, and any shallow collapse states in order
// of decreasing depth. Running an expand/collapse command to a depth N overrides all
// previous commands to depths < N.
#[derive(Debug)]
struct InitialNestedCollapseStateForTopLevelNodes {
    eventual_collapse_state: CollapseState,
    shallow_collapse_states: Vec<(CollapseState, usize)>,
}

impl InitialNestedCollapseStateForTopLevelNodes {
    fn new() -> Self {
        InitialNestedCollapseStateForTopLevelNodes {
            eventual_collapse_state: Expanded,
            shallow_collapse_states: vec![],
        }
    }

    fn update(&mut self, collapse_state: CollapseState, depth: Option<usize>) {
        match depth {
            None => {
                self.eventual_collapse_state = collapse_state;
                self.shallow_collapse_states.clear();
            }
            Some(depth) => {
                // Pop states that apply to a lesser depth; these are now overridden.
                while let Some((_, other_depth)) = self.shallow_collapse_states.last() {
                    if *other_depth <= depth {
                        self.shallow_collapse_states.pop();
                    } else {
                        break;
                    }
                }

                // If the next state is the same one we're applying, we don't need to push our new
                // state.
                let next_state = match self.shallow_collapse_states.last() {
                    Some((state, _)) => *state,
                    None => self.eventual_collapse_state,
                };

                if collapse_state != next_state {
                    self.shallow_collapse_states.push((collapse_state, depth));
                }
            }
        }
    }
}

impl DocState {
    pub fn new() -> Self {
        DocState {
            tokenizer: BasicTapeTokenizer::new(),
            core: DocCore::new(),
            next_top_level_node_index: NodeIndex(0),
            logical_lines_by_start_index: OSBTreeMap::new(),
            collapsible_nodes: BTreeMap::new(),
            initial_nested_collapse_state_for_top_level_nodes:
                InitialNestedCollapseStateForTopLevelNodes::new(),
        }
    }

    #[cfg(test)]
    pub fn new_partial_doc_from_bytes(bytes: &'static [u8]) -> Self {
        let mut doc = Self::new();
        doc.append(bytes);
        doc
    }

    #[cfg(test)]
    pub fn new_from_bytes(bytes: &'static [u8]) -> Self {
        let mut doc = Self::new_partial_doc_from_bytes(bytes);
        doc.eof();
        doc
    }

    pub fn append(&mut self, data: &[u8]) {
        self.tokenizer.feed_more_data(data);
        self.process_additional_tokens(Some(data), false);
        self.maybe_add_new_top_level_nodes();
    }

    pub fn eof(&mut self) {
        self.tokenizer.eof();
        self.process_additional_tokens(None, true);
        self.maybe_add_new_top_level_nodes();
    }

    fn process_additional_tokens(&mut self, current_data: Option<&[u8]>, seen_eof: bool) {
        while let Some(witness) = self.tokenizer.has_enough_data_to_produce_tokens() {
            let current_data = current_data.map(Ref::Transient);
            match self.tokenizer.next_raw_token(witness, current_data) {
                Ok(Some(raw_token)) => self.core.append_raw_token(raw_token),
                Ok(None) => {
                    self.core.append_eof();
                    break;
                }
                Err(err) => {
                    self.core.append_tokenizer_error(err);
                    if seen_eof {
                        self.core.append_eof();
                    }
                    break;
                }
            }
        }
    }

    pub fn maybe_add_new_top_level_nodes(&mut self) {
        let Some(last_completed_top_level_sexp) =
            self.core.node_index_of_last_completed_top_level_sexp
        else {
            // No top level nodes yet.
            return;
        };

        let eventual_collapse_state = self
            .initial_nested_collapse_state_for_top_level_nodes
            .eventual_collapse_state;

        while self.next_top_level_node_index <= last_completed_top_level_sexp {
            let top_level_node_index = self.next_top_level_node_index;

            let logical_lines = self.add_logical_lines_for_top_level_node(top_level_node_index);

            self.next_top_level_node_index = logical_lines.last().unwrap().end_index() + 1;

            for logical_line in logical_lines.iter() {
                self.create_collapsible_nodes(logical_line, eventual_collapse_state);
            }

            self.initialize_shallow_collapse_states(top_level_node_index);
        }
    }

    fn add_logical_lines_for_top_level_node(
        &mut self,
        top_level_node_index: NodeIndex,
    ) -> Vec<LogicalLine> {
        let logical_lines = layout::layout_fully_expanded_node(&self.core, top_level_node_index);

        for logical_line in logical_lines.iter() {
            self.logical_lines_by_start_index
                .insert(logical_line.start_index(), logical_line.clone());
        }

        logical_lines
    }

    fn create_collapsible_nodes(
        &mut self,
        logical_line: &LogicalLine,
        eventual_collapse_state: CollapseState,
    ) {
        // For a given LogicalLine, we can collapse some of the content underneath it if
        // we have a container (i.e., a record, variant tuple/record, or a plain list)
        // that starts on that line, but does not _end_ on that line.
        //
        // If something is wrapped in a singleton, then we'll end up with two "containers"
        // that both start on the same line, but then both end together on a different line.
        // It doesn't make sense to be able to collapse _both_ of these, so we'll say the
        // first one is collapsible (so that "more" content, in terms of more parentheses,
        // get collapsed).

        // We'll keep track of the line where the previous collapsible node ended so we can
        // do this comparison. Use NodeIndex(0), because that's impossible (a collapsible
        // node must span at least two lines, so the end line can't start with index 0),
        // and avoids an awkward option comparison later.
        let mut start_index_of_end_line_of_previous_collapsible_node = NodeIndex(0);

        for node_index in logical_line.node_indexes() {
            let token = self.core.token(node_index);

            let Some(list_end_index) = token.list_end_index() else {
                continue;
            };

            // If the list ends on the same line, we can stop here and stop processing
            // additional nodes in this line, because they are nested inside and will
            // also end on this line.
            if list_end_index <= logical_line.end_index() {
                break;
            }

            // DO need to check list kind here; RecordField might span multiple lines,
            // but is not collapsible.
            match token.list_kind().unwrap() {
                // Not collapsible:
                ListKind::DateTime | ListKind::RecordField => continue,
                // Definitely collapsible:
                ListKind::Record
                | ListKind::VariantRecord
                | ListKind::VariantTuple
                | ListKind::Plain
                // Technically collapsible if it ends up across multiple lines
                | ListKind::Singleton => (),
            }

            let start_of_end_logical_line = self
                .logical_line_of_node_index(list_end_index)
                .start_index();

            if start_of_end_logical_line != start_index_of_end_line_of_previous_collapsible_node {
                self.collapsible_nodes
                    .insert(node_index, eventual_collapse_state);
                start_index_of_end_line_of_previous_collapsible_node = start_of_end_logical_line;
            }
        }
    }

    // Apply any shallow collapsing/expanding that have been applied
    // to top-level nodes previously.
    fn initialize_shallow_collapse_states(&mut self, top_level_node_index: NodeIndex) {
        if matches!(
            self.core.token(top_level_node_index),
            DocumentToken::StartOfList(_)
        ) {
            // Avoiding storing a ref to self because we mutate `collapsible_nodes` as
            // we iterate.
            let range = 0..(self
                .initial_nested_collapse_state_for_top_level_nodes
                .shallow_collapse_states
                .len());
            let mut most_shallow_collapse_state = None;

            for i in range {
                let (collapse_state, depth) = self
                    .initial_nested_collapse_state_for_top_level_nodes
                    .shallow_collapse_states[i];
                most_shallow_collapse_state = Some(collapse_state);

                self.set_collapse_state_on_children(
                    Some(top_level_node_index),
                    collapse_state,
                    depth - 1,
                );
            }

            // Finally, set the collapse state on the top level node itself. If this
            // is none, then a single deep collapse state was set, and used as the
            // default, so the top-level node is already in the desired state.
            if let Some(collapse_state) = most_shallow_collapse_state {
                if let Some(state) = self.collapsible_nodes.get_mut(&top_level_node_index) {
                    *state = collapse_state;
                }
            }
        }
    }

    pub fn set_collapse_state(
        &mut self,
        node_index: NodeIndex,
        desired_state: CollapseState,
        scope: CollapseScope,
        depth: Option<NonZeroUsize>,
    ) {
        assert!(
            !matches!(self.core.token(node_index), DocumentToken::EndOfList(_)),
            "Cannot set collapse state of the end of a list.",
        );

        // If we're updating the collapse state of all the top level nodes, we need to update
        // our initial state to apply to new top-level nodes that stream in.
        if self.core.parent_index(node_index).is_none()
            && matches!(scope, CollapseScope::NodeAndSiblings)
        {
            self.initial_nested_collapse_state_for_top_level_nodes
                .update(desired_state, depth.map(NonZeroUsize::get));
        }

        match depth {
            None => {
                // We implement deep collapsing/expanding in a more efficient manner by simply
                // updating all the collapsible nodes in a certain range, rather than traversing
                // the whole subtree and having to check how nested we are.

                match scope {
                    CollapseScope::NodeAndSiblings => {
                        let parent_index = self.core.parent_index(node_index);
                        self.set_deep_collapse_state_on_children(parent_index, desired_state);
                    }
                    CollapseScope::NodeOnly => {
                        // Update the current node
                        if let Some(state) = self.collapsible_nodes.get_mut(&node_index) {
                            *state = desired_state;
                        }
                        self.set_deep_collapse_state_on_children(Some(node_index), desired_state);
                    }
                }
            }
            Some(n) => {
                match scope {
                    CollapseScope::NodeAndSiblings => {
                        let parent_index = self.core.parent_index(node_index);
                        self.set_collapse_state_on_children(parent_index, desired_state, n.get());
                    }
                    CollapseScope::NodeOnly => {
                        // If `node_index` is the start of a record field with a collapsible
                        // value, it itself is not collapsible, so we don't decrement the number
                        // of levels we need to collapse.
                        let remaining_depth =
                            if let Some(state) = self.collapsible_nodes.get_mut(&node_index) {
                                *state = desired_state;
                                n.get() - 1
                            } else {
                                n.get()
                            };

                        self.set_collapse_state_on_children(
                            Some(node_index),
                            desired_state,
                            remaining_depth,
                        );
                    }
                }
            }
        }
    }

    fn set_deep_collapse_state_on_children(
        &mut self,
        parent_index: Option<NodeIndex>,
        desired_state: CollapseState,
    ) {
        let range = match parent_index {
            None => {
                // If we're on a top-level node, we want to update everything in the doc.
                self.collapsible_nodes.range_mut(..)
            }
            Some(parent_index) => {
                // Otherwise, if the node is a list, we'll update everything inside,
                // no matter the depth.
                let DocumentToken::StartOfList(list_metadata) = self.core.token(parent_index)
                else {
                    return;
                };

                let start = parent_index + 1;
                match list_metadata.end_index() {
                    Some(end) => self.collapsible_nodes.range_mut(start..end),
                    // This case should only happen if this node is only partially
                    // streamed in, but we shouldn't allow operations on such nodes.
                    None => self.collapsible_nodes.range_mut(start..),
                }
            }
        };

        for (_, state) in range {
            *state = desired_state;
        }
    }

    fn set_collapse_state_on_children(
        &mut self,
        // Passing in `None` means setting the collapse state on all the top
        // level nodes.
        parent_index: Option<NodeIndex>,
        desired_state: CollapseState,
        depth: usize,
    ) {
        if depth == 0 {
            return;
        }

        let first_child_index = match parent_index {
            None => NodeIndex(0),
            Some(parent_index) => {
                if matches!(self.core.token(parent_index), DocumentToken::StartOfList(_)) {
                    parent_index + 1
                } else {
                    return;
                }
            }
        };

        let mut next_sibling = Some(first_child_index);

        while let Some(sibling_index) = next_sibling {
            let mut rec_depth = depth;
            // Note: since we only decrease depth when we see a collapsible node,
            // different subtrees may get updated to different physical depths
            // because a list in one subtree may have length 2 (and be collapsible),
            // while a list in a different subtree may have length 1, and thus be
            // an uncollapsible singleton. This is usually fine.
            if let Some(state) = self.collapsible_nodes.get_mut(&sibling_index) {
                *state = desired_state;
                rec_depth -= 1;
            }

            self.set_collapse_state_on_children(Some(sibling_index), desired_state, rec_depth);

            next_sibling = self.core.node(sibling_index).next_sibling();
        }
    }

    fn incremental_collapse_or_expand_range(
        &self,
        node_index: NodeIndex,
        scope: CollapseScope,
    ) -> Range<NodeIndex> {
        match scope {
            CollapseScope::NodeOnly => match self.core.token(node_index).list_end_index() {
                None => node_index..(node_index + 1),
                Some(end_index) => node_index..end_index,
            },
            CollapseScope::NodeAndSiblings => match self.core.parent_index(node_index) {
                None => NodeIndex(0)..self.next_top_level_node_index,
                Some(parent_index) => {
                    let end_index = self
                        .core
                        .token(parent_index)
                        .list_end_index()
                        .expect("a parent node should be a completed list");
                    (parent_index + 1)..end_index
                }
            },
        }
    }

    fn num_collapsible_parents(&self, mut node_index: NodeIndex) -> usize {
        let mut num_collapsible_parents = 0;
        while let Some(parent_index) = self.core.parent_index(node_index) {
            if self.collapsible_nodes.contains_key(&parent_index) {
                num_collapsible_parents += 1;
            }
            node_index = parent_index;
        }
        num_collapsible_parents
    }

    fn num_collapsible_parents_of_deepest_visible_expanded_node(
        &self,
        range: Range<NodeIndex>,
    ) -> Option<usize> {
        let mut max_seen = None;
        let mut collapsibles = self.collapsible_nodes.range(range.start..);

        while let Some((node_index, collapse_state)) = collapsibles.next() {
            if range.end <= *node_index {
                break;
            }

            match collapse_state {
                CollapseState::Collapsed => {
                    // Skip past hidden nodes in this sub-tree
                    if let Some(end_index) = self.core.token(*node_index).list_end_index() {
                        collapsibles = self.collapsible_nodes.range((end_index + 1)..);
                    }
                }
                CollapseState::Expanded => {
                    let num_collapsible_parents = self.num_collapsible_parents(*node_index);
                    max_seen = Some(max_seen.map_or(num_collapsible_parents, |m| {
                        usize::max(m, num_collapsible_parents)
                    }));
                }
            }
        }

        max_seen
    }

    pub fn collapse_more(
        &mut self,
        node_index: NodeIndex,
        scope: CollapseScope,
        depth: NonZeroUsize,
    ) {
        let nodes_in_range = self.incremental_collapse_or_expand_range(node_index, scope);
        let Some(num_collapsible_parents_of_deepest_visible_expanded_node) =
            self.num_collapsible_parents_of_deepest_visible_expanded_node(nodes_in_range.clone())
        else {
            // Nothing to do if no visible expanded nodes.
            return;
        };

        let num_collapsible_parents = self.num_collapsible_parents(node_index);

        // Dumb way to do this. Collapse everything up to the desired depth, then
        // expand back the visible range. This will collapse things that were hidden
        // behind collapsed parents, which we maybe don't want.
        // NEVER MIND, THIS WILL EXPAND THINGS THAT WERE COLLAPSED. WE DON'T WANT THIS.

        // If `node_index` or a sibling is the deepest expanded, then these nums will be the same, and
        // we'll want to collapse 1 level.
        let collapse_depth = NonZeroUsize::new(
            num_collapsible_parents_of_deepest_visible_expanded_node - num_collapsible_parents + 1,
        )
        .unwrap();

        // Collapse to that depth.
        self.set_collapse_state(
            node_index,
            CollapseState::Collapsed,
            scope,
            Some(collapse_depth),
        );

        // Now expand back out.
        if let Some(expand_depth) =
            NonZeroUsize::new(collapse_depth.get().saturating_sub(depth.get()))
        {
            self.set_collapse_state(
                node_index,
                CollapseState::Expanded,
                scope,
                Some(expand_depth),
            );
        }
    }

    fn num_collapsible_parents_of_shallowest_collapsed_node(
        &self,
        min_collapsible_parents: usize,
        range: Range<NodeIndex>,
    ) -> usize {
        let mut min_seen = usize::MAX;
        let mut collapsibles = self.collapsible_nodes.range(range.start..);

        while let Some((node_index, collapse_state)) = collapsibles.next() {
            if range.end <= *node_index {
                break;
            }

            let node_collapse_depth = self.num_collapsible_parents(*node_index);

            match collapse_state {
                CollapseState::Collapsed => {
                    min_seen = usize::min(min_seen, node_collapse_depth);
                    // If we've found a collapsed node at the shallowest depth possible,
                    // let's quit early.
                    if min_seen == min_collapsible_parents {
                        return min_seen;
                    }
                }
                CollapseState::Expanded => (),
            }

            // If the node is as deep or deeper than the shallowest value, we can skip
            // over its contents.
            if min_seen <= node_collapse_depth {
                if let Some(end_index) = self.core.token(*node_index).list_end_index() {
                    collapsibles = self.collapsible_nodes.range((end_index + 1)..);
                }
            }
        }

        min_seen
    }

    pub fn expand_more(
        &mut self,
        node_index: NodeIndex,
        scope: CollapseScope,
        depth: NonZeroUsize,
    ) {
        let nodes_in_range = self.incremental_collapse_or_expand_range(node_index, scope);
        let num_collapse_parents_of_node = self.num_collapsible_parents(node_index);
        let min_collapsible_parents_of_shallowest_collapsed_node = self
            .num_collapsible_parents_of_shallowest_collapsed_node(
                num_collapse_parents_of_node,
                nodes_in_range.clone(),
            );

        // These two min values will be the same if `node_index` or a sibling is collapsed,
        // in which case we want to expand one (or N) levels.
        let depth_to_expand = NonZeroUsize::new(
            min_collapsible_parents_of_shallowest_collapsed_node - num_collapse_parents_of_node
                + depth.get(),
        )
        .unwrap();

        self.set_collapse_state(
            node_index,
            CollapseState::Expanded,
            scope,
            Some(depth_to_expand),
        );
    }

    pub fn first_logical_line(&self) -> Option<LogicalLine> {
        self.logical_lines_by_start_index
            .first_key_value()
            .map(|(_start_index, logical_line)| logical_line.clone())
    }

    pub fn last_logical_line(&self) -> Option<LogicalLine> {
        self.logical_lines_by_start_index
            .last_key_value()
            .map(|(_start_index, logical_line)| logical_line.clone())
    }

    pub fn num_logical_lines(&self) -> usize {
        self.logical_lines_by_start_index.len()
    }

    pub fn line_number(&self, logical_line: &LogicalLine) -> usize {
        1 + self
            .logical_lines_by_start_index
            .rank_of(&logical_line.start_index())
            .expect("to find logical line start in `logical_lines_by_start_index`")
    }

    pub fn logical_line_at_line_number(&self, line_number: NonZeroUsize) -> Option<LogicalLine> {
        self.logical_lines_by_start_index
            .get_by_rank(line_number.get() - 1)
            .map(|(_start_index, logical_line)| logical_line.clone())
    }

    pub fn maybe_logical_line_of_node_index(&self, node_index: NodeIndex) -> Option<LogicalLine> {
        let mut range = self
            .logical_lines_by_start_index
            .range(NodeIndex(0)..=node_index);
        match range.next_back() {
            None => None,
            Some((_start_index, logical_line)) => {
                if node_index <= logical_line.end_index() {
                    Some(logical_line.clone())
                } else {
                    None
                }
            }
        }
    }

    pub fn logical_line_of_node_index(&self, node_index: NodeIndex) -> LogicalLine {
        self.maybe_logical_line_of_node_index(node_index).unwrap()
    }
}

#[cfg(test)]
pub(super) mod test_helpers {
    use super::*;

    use crate::sexp::layout;

    pub fn nz(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    impl DocState {
        pub fn all_logical_lines(&self) -> Vec<LogicalLine> {
            self.logical_lines_by_start_index
                .values()
                .cloned()
                .collect::<Vec<_>>()
        }

        pub fn dump_all_logical_lines(&self) -> String {
            layout::tests::show_logical_lines(&self.core, self.all_logical_lines())
        }

        pub fn compute_collapse_state_changes_from<T, F>(&mut self, mut f: F) -> (String, T)
        where
            F: FnMut(&mut Self) -> T,
        {
            let prev_collapsible_nodes = self.collapsible_nodes.clone();
            let x = f(self);
            let changes =
                diff_collapsible_node_states(prev_collapsible_nodes, &self.collapsible_nodes);
            (changes, x)
        }
    }

    pub fn diff_collapsible_node_states(
        prev_collapsible_nodes: BTreeMap<NodeIndex, CollapseState>,
        new_collapsible_nodes: &BTreeMap<NodeIndex, CollapseState>,
    ) -> String {
        assert_eq!(prev_collapsible_nodes.len(), new_collapsible_nodes.len());

        let mut changes = vec![];
        for (node_index, collapsed_state) in prev_collapsible_nodes.iter() {
            let new_collapsed_state = new_collapsible_nodes.get(node_index).unwrap();
            if collapsed_state != new_collapsed_state {
                let change = format!("{:?}({})", new_collapsed_state, node_index.0);
                changes.push(change);
            }
        }

        changes.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::action::CollapseScope::*;

    use insta::{allow_duplicates, assert_snapshot};

    fn new_doc(bytes: &'static [u8]) -> DocState {
        DocState::new_from_bytes(bytes)
    }

    #[test]
    fn add_new_top_level_nodes_as_they_are_available() {
        let mut doc = DocState::new();
        assert_snapshot!(doc.dump_all_logical_lines(), @"");

        doc.append(b"(key1 value1)(key2 ");
        assert_snapshot!(doc.dump_all_logical_lines(), @" 0..=3  : (key1 value1)");

        doc.append(b"value2)trailing_atom");
        assert_snapshot!(doc.dump_all_logical_lines(), @r"
        0..=3  : (key1 value1)
        4..=7  : (key2 value2)
        ");

        doc.eof();
        assert_snapshot!(doc.dump_all_logical_lines(), @r"
        0..=3  : (key1 value1)
        4..=7  : (key2 value2)
        8..=8  : trailing_atom
        ");
    }

    #[test]
    fn handle_tokenization_errors_in_doc() {
        let mut doc = DocState::new();

        doc.append(b"a |# b");
        assert_snapshot!(doc.dump_all_logical_lines(), @r"
        0..=0  : a
        1..=1  : ERR: TokenizationError(UnexpectedEndOfBlockComment)
        ");

        // Someday: The `BasicTapeTokenizer` doesn't handle receiving more input
        // after tokenization errors very well, so we get this awkward and
        // misleading `EofCalledMultipleTimes` error.
        doc.eof();
        assert_snapshot!(doc.dump_all_logical_lines(), @r"
        0..=0  : a
        1..=1  : ERR: TokenizationError(UnexpectedEndOfBlockComment)
        2..=2  : ERR: TokenizationError(EofCalledMultipleTimes)
        ");
    }

    #[test]
    fn handle_tokenization_errors_at_eof() {
        let mut doc = DocState::new();
        doc.append(b"(\"a b");
        assert_snapshot!(doc.dump_all_logical_lines(), @"");

        doc.eof();
        assert_snapshot!(doc.dump_all_logical_lines(), @r"
        0..=0  : (
        1..=1  :  ERR: TokenizationError(UnexpectedEofWhileInInQuotedAtom)
        2..=2  :  ERR: Unexpected EOF while parsing list
        3..=3  :
        ");

        let mut doc = DocState::new();
        doc.append(b"#| a");
        assert_snapshot!(doc.dump_all_logical_lines(), @"");

        doc.eof();
        assert_snapshot!(doc.dump_all_logical_lines(), @" 0..=0  : ERR: TokenizationError(UnexpectedEofWhileInBlockComment)");
    }

    fn print_collapse_state_changes(
        doc: &mut DocState,
        node_index: usize,
        collapse_state: CollapseState,
        scope: CollapseScope,
        depth: Option<usize>,
    ) -> String {
        let depth = depth.map(test_helpers::nz);
        let (result, ()) = doc.compute_collapse_state_changes_from(|doc| {
            doc.set_collapse_state(NodeIndex(node_index), collapse_state, scope, depth)
        });

        result
    }

    #[test]
    fn test_collapsing_and_expanding_nodes() {
        let mut doc = new_doc(
            b"((a 1)(b ((cc 3)(dd 4)(ee ((fff 5)(ggg 6)))))(h ((ii 7)(jj 8))))((w 1)(xx yy zz))",
        );
        assert_snapshot!(doc.dump_all_logical_lines(), @r"
         0..=4  : ((a 1)
         5..=7  :  (b (
         8..=11 :    (cc 3)
        12..=15 :    (dd 4)
        16..=18 :    (ee (
        19..=22 :      (fff 5)
        23..=30 :      (ggg 6)))))
        31..=33 :  (h (
        34..=37 :    (ii 7)
        38..=44 :    (jj 8))))
        45..=49 : ((w 1)
        50..=51 :  (xx
        52..=52 :   yy
        53..=55 :   zz))
        ");

        let f = print_collapse_state_changes;

        assert_snapshot!(f(&mut doc, 5, Collapsed, NodeOnly, Some(1)), @"Collapsed(7)");
        assert_snapshot!(f(&mut doc, 5, Collapsed, NodeAndSiblings, Some(1)), @"Collapsed(33)");
        assert_snapshot!(f(&mut doc, 5, Expanded, NodeOnly, Some(1)), @"Expanded(7)");
        assert_snapshot!(f(&mut doc, 5, Collapsed, NodeAndSiblings, Some(1)), @"Collapsed(7)");

        assert_snapshot!(f(&mut doc, 0, Collapsed, NodeAndSiblings, Some(1)), @"Collapsed(0) Collapsed(45)");
        assert_snapshot!(f(&mut doc, 0, Collapsed, NodeAndSiblings, Some(2)), @"Collapsed(50)");
        assert_snapshot!(f(&mut doc, 1, Collapsed, NodeAndSiblings, None), @"Collapsed(18)");

        assert_snapshot!(f(&mut doc, 1, Expanded, NodeAndSiblings, None), @"Expanded(7) Expanded(18) Expanded(33)");
        assert_snapshot!(f(&mut doc, 0, Expanded, NodeAndSiblings, None), @"Expanded(0) Expanded(45) Expanded(50)");
    }

    #[test]
    fn test_collapsing_and_expanding_non_lists() {
        let mut doc = new_doc(b"0 ((1 2) #| comment |# (3 4)) (5 6 7)");
        assert_snapshot!(doc.dump_all_logical_lines(), @r"
         0..=0  : 0
         1..=3  : ((1
         4..=5  :   2)
         6..=6  :  #| comment |#
         7..=8  :  (3
         9..=11 :   4))
        12..=13 : (5
        14..=14 :  6
        15..=16 :  7)
        ");

        let f = print_collapse_state_changes;

        assert_snapshot!(f(&mut doc, 6, Collapsed, NodeOnly, None), @"");
        assert_snapshot!(f(&mut doc, 6, Expanded, NodeOnly, None), @"");
        assert_snapshot!(f(&mut doc, 6, Collapsed, NodeAndSiblings, None), @"Collapsed(2) Collapsed(7)");

        // Expand everything
        assert_snapshot!(f(&mut doc, 1, Expanded, NodeAndSiblings, None), @"Expanded(2) Expanded(7)");

        assert_snapshot!(f(&mut doc, 0, Collapsed, NodeAndSiblings, Some(2)), @"Collapsed(1) Collapsed(2) Collapsed(7) Collapsed(12)");
    }

    #[test]
    #[should_panic(expected = "Cannot set collapse state of the end of a list")]
    fn test_cant_collapse_closing_parens() {
        let mut doc = new_doc(b"(1 #||#)");
        doc.set_collapse_state(NodeIndex(3), Collapsed, NodeOnly, None);
    }

    #[test]
    #[should_panic(expected = "Cannot set collapse state of the end of a list")]
    fn test_cant_expand_closing_parens() {
        let mut doc = new_doc(b"(1 #||#)");
        doc.set_collapse_state(NodeIndex(3), Expanded, NodeOnly, None);
    }

    #[test]
    fn test_initial_nested_collapse_state_for_top_level_nodes() {
        let mut state = InitialNestedCollapseStateForTopLevelNodes::new();

        let dump = |state: &InitialNestedCollapseStateForTopLevelNodes| {
            let eventual = format!("eventual = {:?}", state.eventual_collapse_state);
            let shallow = format!("shallow  = {:?}", state.shallow_collapse_states);
            format!("{eventual}\n{shallow}")
        };

        assert_snapshot!(dump(&state), @r"
        eventual = Expanded
        shallow  = []
        ");

        state.update(Collapsed, None);
        assert_snapshot!(dump(&state), @r"
        eventual = Collapsed
        shallow  = []
        ");

        state.update(Collapsed, Some(5));
        assert_snapshot!(dump(&state), @r"
        eventual = Collapsed
        shallow  = []
        ");

        state.update(Expanded, Some(3));
        assert_snapshot!(dump(&state), @r"
        eventual = Collapsed
        shallow  = [(Expanded, 3)]
        ");

        state.update(Expanded, Some(1));
        assert_snapshot!(dump(&state), @r"
        eventual = Collapsed
        shallow  = [(Expanded, 3)]
        ");

        state.update(Collapsed, Some(2));
        assert_snapshot!(dump(&state), @r"
        eventual = Collapsed
        shallow  = [(Expanded, 3), (Collapsed, 2)]
        ");

        state.update(Expanded, Some(5));
        assert_snapshot!(dump(&state), @r"
        eventual = Collapsed
        shallow  = [(Expanded, 5)]
        ");

        state.update(Collapsed, Some(6));
        assert_snapshot!(dump(&state), @r"
        eventual = Collapsed
        shallow  = []
        ");
    }

    #[test]
    fn test_deep_collapsing_and_expanding_applies_to_new_top_level_nodes() {
        fn check(actions: Vec<(CollapseState, Option<usize>)>) -> String {
            allow_duplicates! {
                let mut doc = DocState::new();
                doc.append(b"start ");

                for (collapse_state, depth) in actions.into_iter() {
                    let depth = depth.map(test_helpers::nz);
                    doc.set_collapse_state(NodeIndex(0), collapse_state, NodeAndSiblings, depth);
                }

                doc.append(b"((1 (4 (6 (8 _)))))");
                assert_snapshot!(doc.dump_all_logical_lines(), @r"
                 0..=0  : start
                 1..=3  : ((1
                 4..=5  :   (4
                 6..=7  :    (6
                 8..=9  :     (8
                10..=15 :      _)))))
                ");

                let collapse_states = doc
                    .collapsible_nodes
                    .iter()
                    .map(|(node_index, state)| format!("{} => {state:?}", node_index.0))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{:?}", collapse_states)
            }
        }

        assert_snapshot!(
            check(vec![]),
            @r#""1 => Expanded, 4 => Expanded, 6 => Expanded, 8 => Expanded""#,
        );

        assert_snapshot!(
            check(vec![(Collapsed, None)]),
            @r#""1 => Collapsed, 4 => Collapsed, 6 => Collapsed, 8 => Collapsed""#,
        );

        assert_snapshot!(
            check(vec![(Collapsed, None), (Expanded, Some(1))]),
            @r#""1 => Expanded, 4 => Collapsed, 6 => Collapsed, 8 => Collapsed""#,
        );

        assert_snapshot!(
            check(vec![(Collapsed, None), (Expanded, Some(3)), (Collapsed, Some(2)), (Expanded, Some(1))]),
            @r#""1 => Expanded, 4 => Collapsed, 6 => Expanded, 8 => Collapsed""#,
        );
    }
}
