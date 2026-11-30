//! Source-ordered stack/column candidates for heterogeneous narrative slides.
use super::*;

pub(super) fn ordered_body_flow(nodes: &[SemanticNode]) -> bool {
    if canonical_text_image_pair(nodes) {
        return false;
    }
    #[derive(Default)]
    struct Facts {
        blocks: usize,
        table: bool,
        media: bool,
        text: bool,
    }
    fn inspect(nodes: &[SemanticNode], facts: &mut Facts) {
        for node in nodes {
            if node.role == SemanticRole::Caption {
                continue;
            }
            if let SemanticContent::Children(children) = &node.content {
                inspect(children, facts);
                continue;
            }
            facts.blocks += 1;
            match node.content {
                SemanticContent::Table(_) => facts.table = true,
                SemanticContent::Image(_) | SemanticContent::Svg(_) | SemanticContent::Chart(_) => {
                    facts.media = true
                }
                SemanticContent::Text(_) | SemanticContent::List(_) | SemanticContent::Code(_) => {
                    facts.text = true
                }
                _ => {}
            }
        }
    }
    let mut facts = Facts::default();
    inspect(nodes, &mut facts);
    facts.blocks > 1 && (facts.table || facts.media && facts.text)
}

/// When adjacent related media/copy already share a lane, fit them together so
/// media containment reserves the copy's height instead of consuming its space.
pub(super) fn rendering_groups<'a>(
    groups: &[FlowGroup<'a>],
    assignment: &[usize],
    relations: &[MediaTextRelation],
) -> Vec<(FlowGroup<'a>, usize)> {
    let mut output: Vec<(FlowGroup<'a>, usize)> = Vec::new();
    for (group, slot) in rendering_runs(groups, assignment) {
        let merge = output.last().is_some_and(|(before, previous_slot)| {
            *previous_slot == slot
                && group.units.iter().all(|unit| {
                    matches!(
                        unit.node.content,
                        SemanticContent::Text(_)
                            | SemanticContent::List(_)
                            | SemanticContent::Code(_)
                    )
                })
                && relations.iter().any(|relation| {
                    !relation.explicit_caption
                        && group_contains(before, relation.media_node_id)
                        && group_contains(&group, relation.text_node_id)
                })
        });
        if merge {
            output
                .last_mut()
                .expect("previous group exists")
                .0
                .units
                .extend(group.units);
        } else {
            output.push((group, slot));
        }
    }
    output
}

impl DeckPlanner {
    pub(super) fn ordered_assignments(
        &self,
        pattern: Pattern,
        groups: &[FlowGroup<'_>],
        slots: usize,
        cuts: Option<&BTreeSet<usize>>,
    ) -> Vec<Vec<usize>> {
        if !self.ordered_flow {
            return pattern.assignments(groups, slots, cuts);
        }
        match pattern {
            Pattern::Stack => vec![vec![0; groups.len()]],
            Pattern::FlowColumns2 => {
                // A table may continue on another page, but remains one native
                // table on each page rather than splitting across both columns.
                let cuts = (1..groups.len())
                    .filter(|cut| {
                        if cuts.is_some_and(|allowed| !allowed.contains(cut)) {
                            return false;
                        }
                        let before = groups[*cut - 1].units.last();
                        let after = groups[*cut].units.first();
                        !before.zip(after).is_some_and(|(before, after)| {
                            before.node.id == after.node.id
                                && matches!(before.node.content, SemanticContent::Table(_))
                        })
                    })
                    .collect::<BTreeSet<_>>();
                bounded_flow_assignments(groups, slots, usize::MAX, Some(&cuts))
            }
            _ => Vec::new(),
        }
    }
}
