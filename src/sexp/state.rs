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

impl CollapseState {
    pub fn is_collapsed(&self) -> bool {
        match *self {
            Collapsed => true,
            Expanded => false,
        }
    }

    pub fn is_expanded(&self) -> bool {
        !self.is_collapsed()
    }
}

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
// of decreasing depth. Running a command to expand/collapse top-level nodes N levels overrides
// all previous commands for levels < N.
#[derive(Debug)]
struct InitialNestedCollapseStateForTopLevelNodes {
    eventual_collapse_state: CollapseState,
    shallow_collapse_states_to_depths: Vec<(CollapseState, usize)>,
}

impl InitialNestedCollapseStateForTopLevelNodes {
    fn new() -> Self {
        InitialNestedCollapseStateForTopLevelNodes {
            eventual_collapse_state: Expanded,
            shallow_collapse_states_to_depths: vec![],
        }
    }

    fn update_shallow_collapse_states(
        &mut self,
        collapse_state: CollapseState,
        levels: Option<NonZeroUsize>,
    ) {
        match levels {
            None => {
                self.eventual_collapse_state = collapse_state;
                self.shallow_collapse_states_to_depths.clear();
            }
            Some(levels) => {
                let depth = levels.get() - 1;

                // Pop states that apply to a lesser depth; these are now overridden.
                while let Some((_, other_depth)) = self.shallow_collapse_states_to_depths.last() {
                    if *other_depth <= depth {
                        self.shallow_collapse_states_to_depths.pop();
                    } else {
                        break;
                    }
                }

                // If the next state is the same one we're applying, we don't need to push our new
                // state.
                let next_state = match self.shallow_collapse_states_to_depths.last() {
                    Some((state, _)) => *state,
                    None => self.eventual_collapse_state,
                };

                if collapse_state != next_state {
                    self.shallow_collapse_states_to_depths
                        .push((collapse_state, depth));
                }
            }
        }
    }

    fn set_collapse_state_at_and_past_depth(
        &mut self,
        deep_collapse_state: CollapseState,
        depth: usize,
    ) {
        if depth == 0 {
            self.eventual_collapse_state = deep_collapse_state;
            self.shallow_collapse_states_to_depths.clear();
            return;
        }

        // The state of nodes at `depth` and higher will now be determined by the
        // eventual collapse state, so we'll want to drop the shallow states that
        // are partially overwritten by that. After we do that we need to make sure
        // we haven't touched anything up to `depth - 1`, so let's see what the state
        // there should be:
        let state_before_set_depth = self
            .shallow_collapse_states_to_depths
            .iter()
            .rev()
            .find(|(_, to_depth)| *to_depth >= depth - 1)
            .map(|(state, _)| *state)
            .unwrap_or(self.eventual_collapse_state);

        // Now let's set the eventual state, and drop the shallow states that are
        // overwritten by the new eventual state. We'll want to make the state at
        // `depth - 1` is still correct, so the easiest way to do that is just also
        // remove a shallow state set to that point if it exists, and then push a
        // new shallow state to `depth - 1`.
        self.eventual_collapse_state = deep_collapse_state;
        self.shallow_collapse_states_to_depths
            .retain(|(_, to_depth)| *to_depth < depth - 1);

        self.shallow_collapse_states_to_depths
            .insert(0, (state_before_set_depth, depth - 1));

        // Now our problem might be that our state isn't normalized, and the deepest
        // shallow state sets the state as the eventual state. We'll check for that now.
        //
        // Technically this loop can only run once, but it's difficult to give a succinct
        // explanation of why that's true. It's easier to trust the while loop.
        while let Some((state, _)) = self.shallow_collapse_states_to_depths.first() {
            if *state == self.eventual_collapse_state {
                self.shallow_collapse_states_to_depths.remove(0);
            } else {
                break;
            }
        }
    }

    fn set_collapsed_at_and_past_depth(&mut self, depth: usize) {
        self.set_collapse_state_at_and_past_depth(Collapsed, depth);
    }
}

#[derive(Copy, Clone, Debug)]
enum WhichNodes {
    All,
    Visible,
    VisibleAndExpanded,
}

macro_rules! impl_iter_collapsible_nodes {
    ($name:ident, $range_fn:ident $(, $m:tt)?) => {
        fn $name(
            & $($m)? self,
            node_index: NodeIndex,
            scope: CollapseScope,
            which_nodes: WhichNodes,
            max_depth: Option<usize>,
            mut f: impl FnMut(&NodeIndex, & $($m)? CollapseState, usize, &mut usize),
        ) {
            let range = self.collapsible_nodes_range(node_index, scope);

            let end = range.end;
            let mut rest = self.collapsible_nodes.$range_fn(range.start..);
            let mut end_of_parents = vec![];
            let mut max_depth = max_depth.unwrap_or(usize::MAX);

            while let Some((node_index, collapse_state)) = rest.next() {
                if end <= *node_index {
                    break;
                }

                // Pop any parents we've moved past.
                'pop_parents: while let Some(end_of_parent) = end_of_parents.last() {
                    if *end_of_parent < *node_index {
                        end_of_parents.pop();
                    } else {
                        break 'pop_parents;
                    }
                }

                let mut skip_past_end_of_parent = false;
                let mut skip_past_end_of_node = false;

                let depth = end_of_parents.len();

                // We could always set `skip_past_end_of_node` to true when `depth == max_depth`,
                // but that will require calling `range`/`range_mut` again. If the node has no
                // collapsible children then we save a call `range`/`range_mut` again because
                // we'll have popped back up to another node with `depth < max_depth`. That case
                // is probably common enough that it's worth the extra half-iteration of this
                // loop in the case where it's not true.
                if depth > max_depth {
                    skip_past_end_of_parent = true;
                } else {
                    let call_f;

                    match which_nodes {
                        WhichNodes::All => {
                            call_f = true;
                        }
                        WhichNodes::Visible => {
                            call_f = true;
                            skip_past_end_of_node = collapse_state.is_collapsed();
                        }
                        WhichNodes::VisibleAndExpanded => {
                            call_f = collapse_state.is_expanded();
                            skip_past_end_of_node = collapse_state.is_collapsed();
                        }
                    };

                    if call_f {
                        f(node_index, collapse_state, depth, &mut max_depth);
                    }
                }

                if skip_past_end_of_parent {
                    let Some(end_index) = end_of_parents.pop() else {
                        // No parent means we're looking a top-level nodes,
                        // so skipping past them means we're done processing
                        // everything in the doc.
                        return;
                    };

                    rest = self.collapsible_nodes.$range_fn((end_index + 1)..);
                } else {
                    let end_of_node = self.core.token(*node_index).list_end_index().unwrap();
                    if skip_past_end_of_node {
                        rest = self.collapsible_nodes.$range_fn((end_of_node + 1)..);
                    } else {
                        end_of_parents.push(end_of_node);
                    }
                }
            }
        }
    };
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

    fn collapsible_nodes_range(
        &self,
        node_index: NodeIndex,
        scope: CollapseScope,
    ) -> Range<NodeIndex> {
        match scope {
            CollapseScope::NodeOnly => match self.core.token(node_index).list_end_index() {
                None => node_index..(node_index + 1),
                Some(end_index) => node_index..(end_index + 1),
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

    impl_iter_collapsible_nodes!(iter_collapsible_nodes, range);
    impl_iter_collapsible_nodes!(iter_collapsible_nodes_mut, range_mut, mut);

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
                .shallow_collapse_states_to_depths
                .len());
            let mut most_shallow_collapse_state = None;

            for i in range {
                let (desired_collapse_state, depth) = self
                    .initial_nested_collapse_state_for_top_level_nodes
                    .shallow_collapse_states_to_depths[i];
                most_shallow_collapse_state = Some(desired_collapse_state);

                self.iter_collapsible_nodes_mut(
                    top_level_node_index,
                    CollapseScope::NodeOnly,
                    WhichNodes::All,
                    Some(depth),
                    |_node_index, node_collapse_state, _depth, _max_depth| {
                        *node_collapse_state = desired_collapse_state
                    },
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
        levels: Option<NonZeroUsize>,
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
                .update_shallow_collapse_states(desired_state, levels);
        }

        match levels {
            None => {
                self.deep_set_collapse_state(node_index, desired_state, scope);
            }
            Some(n) => {
                let max_depth = n.get() - 1;

                self.iter_collapsible_nodes_mut(
                    node_index,
                    scope,
                    WhichNodes::All,
                    Some(max_depth),
                    |_node_index, collapse_state, _depth, _max_depth| {
                        *collapse_state = desired_state;
                    },
                );
            }
        }
    }

    // We implement deep collapsing/expanding in a more efficient manner by simply
    // updating all the collapsible nodes in a certain range, rather than traversing
    // the whole subtree and having to check how nested we are.
    pub fn deep_set_collapse_state(
        &mut self,
        node_index: NodeIndex,
        desired_state: CollapseState,
        scope: CollapseScope,
    ) {
        let range = self.collapsible_nodes_range(node_index, scope);
        for (_, collapse_state) in self.collapsible_nodes.range_mut(range) {
            *collapse_state = desired_state;
        }
    }

    pub fn collapse_more(
        &mut self,
        node_index: NodeIndex,
        scope: CollapseScope,
        levels: NonZeroUsize,
    ) {
        let mut seen_any_expanded = false;
        let mut depth_of_deepest_visible_expanded_node = 0;

        self.iter_collapsible_nodes(
            node_index,
            scope,
            WhichNodes::VisibleAndExpanded,
            None,
            |_node_index, _collapse_state, depth, _max_depth| {
                seen_any_expanded = true;
                depth_of_deepest_visible_expanded_node =
                    usize::max(depth_of_deepest_visible_expanded_node, depth);
            },
        );

        if !seen_any_expanded {
            // Nothing to do if no visible expanded nodes.
            return;
        };

        // If `levels` is 1, then we only want to collapse that deepest level.
        let min_depth_to_collapse =
            depth_of_deepest_visible_expanded_node.saturating_sub(levels.get() - 1);

        // When we we're updating top-level nodes, make the initial nested collapse
        // states based on the shallowest thing we're definitely collapsing.
        //
        // Possibly we could only update the collapsed-at range between `min_depth_to_collapse`
        // and `depth_of_deepest_visible_expanded_node`, but that feels like overkill.
        if self.core.parent_index(node_index).is_none()
            && matches!(scope, CollapseScope::NodeAndSiblings)
        {
            self.initial_nested_collapse_state_for_top_level_nodes
                .set_collapsed_at_and_past_depth(min_depth_to_collapse);
        }

        self.iter_collapsible_nodes_mut(
            node_index,
            scope,
            WhichNodes::VisibleAndExpanded,
            Some(depth_of_deepest_visible_expanded_node),
            |_node_index, collapse_state, depth, _max_depth| {
                if min_depth_to_collapse <= depth {
                    *collapse_state = Collapsed;
                }
            },
        );
    }

    pub fn expand_more(
        &mut self,
        node_index: NodeIndex,
        scope: CollapseScope,
        levels: NonZeroUsize,
    ) {
        let mut depth_of_shallowest_collapsed_node = usize::MAX;

        self.iter_collapsible_nodes(
            node_index,
            scope,
            WhichNodes::Visible,
            None,
            |_node_index, collapse_state, depth, max_depth| {
                if collapse_state.is_collapsed() && depth < depth_of_shallowest_collapsed_node {
                    depth_of_shallowest_collapsed_node = depth;
                    *max_depth = depth;
                }
            },
        );

        if depth_of_shallowest_collapsed_node == usize::MAX {
            // Everything is expanded already.
            return;
        }

        // If the node itself (or a sibling) is collapsed, then
        // `depth_of_shallowest_collapsed_node` will be 0, and we want to expand
        // at least 1 level.
        let depth_to_expand =
            NonZeroUsize::new(depth_of_shallowest_collapsed_node + levels.get()).unwrap();

        // Note that this will update `initial_nested_collapse_state_for_top_level_nodes`
        // when appropriate.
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

        pub fn collapse(&mut self, node_index: usize) {
            *self
                .collapsible_nodes
                .get_mut(&NodeIndex(node_index))
                .unwrap() = Collapsed
        }

        pub fn expand(&mut self, node_index: usize) {
            *self
                .collapsible_nodes
                .get_mut(&NodeIndex(node_index))
                .unwrap() = Expanded
        }

        pub fn expand_all(&mut self) {
            self.deep_set_collapse_state(NodeIndex(0), Expanded, CollapseScope::NodeAndSiblings);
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
    use test_helpers::*;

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

    fn print_iter_collapsible_nodes(
        doc: &mut DocState,
        node_index: usize,
        scope: CollapseScope,
        which_nodes: WhichNodes,
        max_depth: Option<usize>,
    ) -> String {
        let mut visited = vec![];
        doc.iter_collapsible_nodes_mut(
            NodeIndex(node_index),
            scope,
            which_nodes,
            max_depth,
            |node_index, collapse_state, depth, _max_depth| {
                let ch = match collapse_state {
                    CollapseState::Collapsed => 'C',
                    CollapseState::Expanded => 'E',
                };
                visited.push(format!("{ch}({})@{depth}", node_index.0));
            },
        );
        visited.join(" ")
    }

    #[test]
    fn test_iter_collapsible_nodes() {
        let mut doc = new_doc(b"('a ('b (('c d) ('e f))) ((('g)) h)) (('i j) ('k ('l m)))");
        assert_snapshot!(doc.dump_all_logical_lines(), @r"
         0..=1  : ('a
         2..=3  :  ('b
         4..=6  :   (('c
         7..=8  :     d)
         9..=10 :    ('e
        11..=14 :     f)))
        15..=20 :  ((('g))
        21..=23 :   h))
        24..=26 : (('i
        27..=28 :   j)
        29..=30 :  ('k
        31..=32 :   ('l
        33..=36 :    m)))
        ");

        let f = print_iter_collapsible_nodes;
        use CollapseScope::*;
        use WhichNodes::*;

        assert_snapshot!(f(&mut doc, 0, NodeAndSiblings, All, Some(0)), @"E(0)@0 E(24)@0");
        assert_snapshot!(f(&mut doc, 0, NodeAndSiblings, All, Some(1)), @"E(0)@0 E(2)@1 E(15)@1 E(24)@0 E(25)@1 E(29)@1");
        assert_snapshot!(f(&mut doc, 0, NodeAndSiblings, All, Some(2)), @"E(0)@0 E(2)@1 E(4)@2 E(15)@1 E(24)@0 E(25)@1 E(29)@1 E(31)@2");

        assert_snapshot!(f(&mut doc, 0, NodeAndSiblings, All, None), @"E(0)@0 E(2)@1 E(4)@2 E(5)@3 E(9)@3 E(15)@1 E(24)@0 E(25)@1 E(29)@1 E(31)@2");
        assert_snapshot!(f(&mut doc, 0, NodeOnly, All, None), @"E(0)@0 E(2)@1 E(4)@2 E(5)@3 E(9)@3 E(15)@1");
        assert_snapshot!(f(&mut doc, 24, NodeOnly, All, None), @"E(24)@0 E(25)@1 E(29)@1 E(31)@2");

        doc.collapse(2);
        assert_snapshot!(f(&mut doc, 0, NodeOnly, Visible, None), @"E(0)@0 C(2)@1 E(15)@1");
        assert_snapshot!(f(&mut doc, 0, NodeOnly, VisibleAndExpanded, None), @"E(0)@0 E(15)@1");

        assert_snapshot!(f(&mut doc, 2, NodeOnly, Visible, None), @"C(2)@0");
        assert_snapshot!(f(&mut doc, 2, NodeAndSiblings, Visible, None), @"C(2)@0 E(15)@0");
    }

    #[test]
    fn test_iter_collapsible_notes_update_depth_during_iteration() {
        let mut doc = new_doc(b"(0 (2 (4 (6 _))) (12 (14 _)))");
        assert_snapshot!(doc.dump_all_logical_lines(), @r"
         0..=1  : (0
         2..=3  :  (2
         4..=5  :   (4
         6..=7  :    (6
         8..=11 :     _)))
        12..=13 :  (12
        14..=15 :   (14
        16..=19 :    _)))
        ");

        let mut check = |update_max_depth| {
            let mut visited = vec![];
            doc.iter_collapsible_nodes_mut(
                NodeIndex(0),
                CollapseScope::NodeOnly,
                WhichNodes::All,
                None,
                |node_index, _collapse_state, depth, max_depth| {
                    visited.push(format!("{node_index:?}@{depth}"));
                    if update_max_depth && node_index.0 == 4 {
                        *max_depth = 1;
                    }
                },
            );
            visited.join(" ")
        };

        assert_snapshot!(check(false), @"NodeIndex(0)@0 NodeIndex(2)@1 NodeIndex(4)@2 NodeIndex(6)@3 NodeIndex(12)@1 NodeIndex(14)@2");
        // Once we update depth, we don't visit 6 or 14.
        assert_snapshot!(check(true), @"NodeIndex(0)@0 NodeIndex(2)@1 NodeIndex(4)@2 NodeIndex(12)@1");
    }

    fn print_collapse_state_changes(
        doc: &mut DocState,
        node_index: usize,
        collapse_state: CollapseState,
        scope: CollapseScope,
        levels: Option<usize>,
    ) -> String {
        let levels = levels.map(nz);
        let (result, ()) = doc.compute_collapse_state_changes_from(|doc| {
            doc.set_collapse_state(NodeIndex(node_index), collapse_state, scope, levels)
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

    fn print_collapse_more_changes(
        doc: &mut DocState,
        node_index: usize,
        scope: CollapseScope,
        levels: usize,
    ) -> String {
        let levels = nz(levels);
        let (result, ()) = doc.compute_collapse_state_changes_from(|doc| {
            doc.collapse_more(NodeIndex(node_index), scope, levels)
        });

        result
    }

    fn print_expand_more_changes(
        doc: &mut DocState,
        node_index: usize,
        scope: CollapseScope,
        levels: usize,
    ) -> String {
        let levels = nz(levels);
        let (result, ()) = doc.compute_collapse_state_changes_from(|doc| {
            doc.expand_more(NodeIndex(node_index), scope, levels)
        });

        result
    }

    #[test]
    fn test_collapse_and_expand_more() {
        let mut doc = new_doc(b"(0 (2 (4 6)) (9 (11 13))) (17 (19 (21 23)))");
        assert_snapshot!(doc.dump_all_logical_lines(), @r"
         0..=1  : (0
         2..=3  :  (2
         4..=5  :   (4
         6..=8  :    6))
         9..=10 :  (9
        11..=12 :   (11
        13..=16 :    13)))
        17..=18 : (17
        19..=20 :  (19
        21..=22 :   (21
        23..=26 :    23)))
        ");

        let d = &mut doc;
        let c = print_collapse_more_changes;
        let e = print_expand_more_changes;

        // Collapse one level, and then expand it back
        assert_snapshot!(c(d, 0, NodeOnly, 1), @"Collapsed(4) Collapsed(11)");
        assert_snapshot!(e(d, 0, NodeOnly, 1), @"Expanded(4) Expanded(11)");

        // Collapse two levels
        assert_snapshot!(c(d, 0, NodeOnly, 2), @"Collapsed(2) Collapsed(4) Collapsed(9) Collapsed(11)");

        // Partially expand/collapse one level, then collapse/expand one level more.
        d.expand(9);
        assert_snapshot!(c(d, 0, NodeOnly, 1), @"Collapsed(9)");
        d.expand(9);
        assert_snapshot!(e(d, 0, NodeOnly, 1), @"Expanded(2)");

        // Reset, then do the same things, but using NodeAndSiblings
        d.expand_all();
        assert_snapshot!(c(d, 0, NodeOnly, 2), @"Collapsed(2) Collapsed(4) Collapsed(9) Collapsed(11)");
        d.expand(9);
        assert_snapshot!(c(d, 2, NodeAndSiblings, 1), @"Collapsed(9)");
        d.expand(9);
        assert_snapshot!(e(d, 2, NodeAndSiblings, 1), @"Expanded(2)");

        // There's a hidden expanded node (4) behind a collapsed node. We collapse
        // other nodes at that depth, but it doesn't affect the hidden node.
        d.expand_all();
        d.collapse(2);
        assert_snapshot!(c(d, 0, NodeOnly, 3), @"Collapsed(0) Collapsed(9) Collapsed(11)");

        // Check collapsing siblings
        assert_snapshot!(c(d, 0, NodeAndSiblings, 2), @"Collapsed(19) Collapsed(21)");
        assert_snapshot!(e(d, 17, NodeAndSiblings, 1), @"Expanded(0)");

        // One last check for non-top-level nodes, node only
        assert_snapshot!(e(d, 9, NodeOnly, 2), @"Expanded(9) Expanded(11)");

        // Test with large levels:
        d.expand_all();
        assert_snapshot!(c(d, 0, NodeAndSiblings, 100), @"Collapsed(0) Collapsed(2) Collapsed(4) Collapsed(9) Collapsed(11) Collapsed(17) Collapsed(19) Collapsed(21)");
        assert_snapshot!(e(d, 0, NodeAndSiblings, 100), @"Expanded(0) Expanded(2) Expanded(4) Expanded(9) Expanded(11) Expanded(17) Expanded(19) Expanded(21)");
    }

    fn dump_initial_nested_collapse_state(
        state: &InitialNestedCollapseStateForTopLevelNodes,
    ) -> String {
        use std::fmt::Write;

        fn ch(cs: CollapseState) -> char {
            match cs {
                CollapseState::Collapsed => 'C',
                CollapseState::Expanded => 'E',
            }
        }

        let rest = format!("{}...", ch(state.eventual_collapse_state));
        let mut shallow = String::new();
        let mut shallow_states = state.shallow_collapse_states_to_depths.clone();
        let mut depth = 0;
        while let Some((state, to_depth)) = shallow_states.last() {
            if depth == *to_depth {
                let _ = write!(shallow, "{} ", ch(*state));
                shallow_states.pop();
            } else {
                let _ = write!(shallow, "- ");
            }
            depth += 1;
        }

        format!("{shallow}{rest}")
    }

    #[test]
    fn test_initial_nested_collapse_state_for_top_level_nodes_update_shallow() {
        let mut state = InitialNestedCollapseStateForTopLevelNodes::new();
        let p = dump_initial_nested_collapse_state;

        assert_snapshot!(p(&state), @"E...");

        state.update_shallow_collapse_states(Collapsed, None);
        assert_snapshot!(p(&state), @"C...");

        state.update_shallow_collapse_states(Collapsed, Some(nz(5)));
        assert_snapshot!(p(&state), @"C...");

        state.update_shallow_collapse_states(Expanded, Some(nz(3)));
        assert_snapshot!(p(&state), @"- - E C...");

        state.update_shallow_collapse_states(Expanded, Some(nz(1)));
        assert_snapshot!(p(&state), @"- - E C...");

        state.update_shallow_collapse_states(Collapsed, Some(nz(2)));
        assert_snapshot!(p(&state), @"- C E C...");

        state.update_shallow_collapse_states(Expanded, Some(nz(5)));
        assert_snapshot!(p(&state), @"- - - - E C...");

        state.update_shallow_collapse_states(Collapsed, Some(nz(6)));
        assert_snapshot!(p(&state), @"C...");
    }

    #[test]
    fn test_initial_nested_collapse_state_for_top_level_nodes_collapse_at_or_past() {
        fn init(eventual_state: CollapseState) -> InitialNestedCollapseStateForTopLevelNodes {
            let intermediate_state = match eventual_state {
                CollapseState::Expanded => Collapsed,
                CollapseState::Collapsed => Expanded,
            };

            let mut state = InitialNestedCollapseStateForTopLevelNodes::new();
            state.update_shallow_collapse_states(eventual_state, None);
            state.update_shallow_collapse_states(intermediate_state, Some(nz(6)));
            state.update_shallow_collapse_states(eventual_state, Some(nz(3)));

            state
        }

        fn check_set_collapsed_at_and_past(eventual_state: CollapseState) -> String {
            use std::fmt::Write;

            let init_state = dump_initial_nested_collapse_state(&init(eventual_state));
            let mut output = format!("           {init_state}\n");
            let _ = writeln!(output, "           0 1 2 3 4 5 6 7 8");
            for past in 0..9 {
                let mut state = init(eventual_state);
                state.set_collapsed_at_and_past_depth(past);
                let _ = writeln!(
                    output,
                    "past({past}) => {}",
                    dump_initial_nested_collapse_state(&state)
                );
            }
            output
        }

        assert_snapshot!(check_set_collapsed_at_and_past(Collapsed), @r"
                   - - C - - E C...
                   0 1 2 3 4 5 6 7 8
        past(0) => C...
        past(1) => C...
        past(2) => C...
        past(3) => C...
        past(4) => - - C E C...
        past(5) => - - C - E C...
        past(6) => - - C - - E C...
        past(7) => - - C - - E C...
        past(8) => - - C - - E C...
        ");

        assert_snapshot!(check_set_collapsed_at_and_past(Expanded), @r"
                   - - E - - C E...
                   0 1 2 3 4 5 6 7 8
        past(0) => C...
        past(1) => E C...
        past(2) => - E C...
        past(3) => - - E C...
        past(4) => - - E C...
        past(5) => - - E C...
        past(6) => - - E C...
        past(7) => - - E - - C E C...
        past(8) => - - E - - C - E C...
        ");
    }

    #[test]
    fn test_deep_collapsing_and_expanding_applies_to_new_top_level_nodes() {
        fn check(actions: Vec<(CollapseState, Option<usize>)>) -> String {
            allow_duplicates! {
                let mut doc = DocState::new();
                doc.append(b"start ");

                for (collapse_state, levels) in actions.into_iter() {
                    let levels = levels.map(nz);
                    doc.set_collapse_state(NodeIndex(0), collapse_state, NodeAndSiblings, levels);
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

    #[test]
    fn test_collapsing_and_expanding_more_updates_collapse_state_for_new_top_level_nodes() {
        fn check(more_actions: Vec<(CollapseState, usize)>) -> String {
            allow_duplicates! {
                let mut doc = DocState::new();
                doc.append(b"(0 (2 (4 (6 _))))");
                assert_snapshot!(doc.dump_all_logical_lines(), @r"
                0..=1  : (0
                2..=3  :  (2
                4..=5  :   (4
                6..=7  :    (6
                8..=12 :     _))))
                ");

                doc.set_collapse_state(NodeIndex(0), Collapsed, NodeAndSiblings, Some(nz(4)));
                doc.set_collapse_state(NodeIndex(0), Expanded, NodeAndSiblings, Some(nz(3)));
                doc.set_collapse_state(NodeIndex(0), Collapsed, NodeAndSiblings, Some(nz(2)));
                doc.set_collapse_state(NodeIndex(0), Expanded, NodeAndSiblings, Some(nz(1)));


                for (collapse_state, levels) in more_actions.into_iter() {
                    match collapse_state {
                        CollapseState::Collapsed => doc.collapse_more(NodeIndex(0), NodeAndSiblings, nz(levels)),
                        CollapseState::Expanded => doc.expand_more(NodeIndex(0), NodeAndSiblings, nz(levels)),
                    }
                }

                let start = doc.next_top_level_node_index;
                doc.append(b"('a ('b ('c ('d _))))");
                assert_snapshot!(doc.dump_all_logical_lines(), @r"
                 0..=1  : (0
                 2..=3  :  (2
                 4..=5  :   (4
                 6..=7  :    (6
                 8..=12 :     _))))
                13..=14 : ('a
                15..=16 :  ('b
                17..=18 :   ('c
                19..=20 :    ('d
                21..=25 :     _))))
                ");

                doc
                    .collapsible_nodes
                    .iter()
                    .filter(|(node_index, _)| **node_index >= start)
                    .map(|(node_index, state)| format!("{} => {state:?}", node_index.0))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }

        assert_snapshot!(
            check(vec![]),
            @"13 => Expanded, 15 => Collapsed, 17 => Expanded, 19 => Collapsed",
        );

        // Overwrite one level of state
        assert_snapshot!(
            check(vec![(Expanded, 1)]),
            @"13 => Expanded, 15 => Expanded, 17 => Expanded, 19 => Collapsed",
        );

        // Overwrite multiple levels of state
        assert_snapshot!(
            check(vec![(Expanded, 5)]),
            @"13 => Expanded, 15 => Expanded, 17 => Expanded, 19 => Expanded",
        );

        // Even though collapsing more only updated the top-level element, it
        // affects all layers in the new nodes.
        assert_snapshot!(
            check(vec![(Collapsed, 5)]),
            @"13 => Collapsed, 15 => Collapsed, 17 => Collapsed, 19 => Collapsed",
        );
    }
}
