//! Additive slide-quality costs. Hard layout/source constraints are checked before scoring.
//! Every edge describes a fully measured page, so a tail has the same cost for every prefix.
use super::*;

pub(super) const PAGE_DEMERITS: u64 = 10_000;

pub(super) fn compression_demerits(preferred: u32, actual: u32) -> u64 {
    let loss = u64::from(preferred.saturating_sub(actual)) * 1_000 / u64::from(preferred.max(1));
    loss.saturating_mul(loss) / 2
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct CandidateScore {
    pub typography: u64,
    pub alignment_loss: u64,
    pub crop_loss: u64,
    pub relation_loss: u64,
    pub imbalance: u64,
    pub orphaning: u64,
    pub whitespace: u64,
    pub complexity: u64,
    pub break_penalty: u64,
    pub collection_balance: u64,
    pub tie_break: u64,
}

impl CandidateScore {
    /// Squared unused-height and font-loss terms favor balanced, readable pages.
    /// Complexity is deliberately modest: two columns should win when they preserve type.
    pub fn demerits(self) -> u64 {
        PAGE_DEMERITS
            .saturating_add(self.typography)
            .saturating_add(self.alignment_loss.saturating_mul(20))
            .saturating_add(self.crop_loss)
            .saturating_add(self.relation_loss.saturating_mul(4))
            .saturating_add(self.imbalance)
            .saturating_add(self.orphaning.saturating_mul(2_000))
            .saturating_add(self.whitespace / 1_000)
            .saturating_add(self.complexity.saturating_mul(25))
            .saturating_add(self.break_penalty)
            .saturating_add(self.collection_balance)
    }
}

impl Ord for CandidateScore {
    fn cmp(&self, other: &Self) -> Ordering {
        let key = |value: &Self| {
            (
                value.demerits(),
                value.typography,
                value.alignment_loss,
                value.crop_loss,
                value.relation_loss,
                value.imbalance,
                value.orphaning,
                value.whitespace,
                value.complexity,
                (value.break_penalty, value.collection_balance),
                value.tie_break,
            )
        };
        key(self).cmp(&key(other))
    }
}

impl PartialOrd for CandidateScore {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Score {
    pub demerits: u64,
    pub pages: usize,
    pub tie_break: u64,
}

#[derive(Clone, Default)]
pub(super) struct Solution {
    pub score: Score,
    pub pages: Vec<PagePlacement>,
}

impl Solution {
    pub fn prepend(&self, page: CandidatePage) -> Self {
        let mut pages = Vec::with_capacity(self.pages.len() + 1);
        pages.push(PagePlacement {
            topology: page.topology,
            regions: page.placements,
        });
        pages.extend(self.pages.clone());
        Self {
            score: Score {
                demerits: self.score.demerits.saturating_add(page.score.demerits()),
                pages: self.score.pages + 1,
                tie_break: self.score.tie_break.saturating_add(page.score.tie_break),
            },
            pages,
        }
    }
}

/// Body flow columns are a logical-slide choice. Gallery cells, media lanes and
/// table slots are semantic compositions, not a change in the prose column count.
pub(super) const FLOW_COLUMN_MODES: usize = 3;

pub(super) fn flow_columns(topology: TopologyChoice) -> Option<u16> {
    match topology.kind {
        LayoutTopology::Stack => Some(1),
        LayoutTopology::FlowColumns | LayoutTopology::WeightedSplit => Some(topology.slot_count),
        _ => None,
    }
}

pub(super) fn solve(
    end: usize,
    mut edges: impl FnMut(usize) -> Result<Vec<CandidatePage>, PlanError>,
) -> Result<Option<Solution>, PlanError> {
    // Keep a best tail per common column count. One locally cheapest tail can
    // otherwise discard the only tail compatible with an earlier page.
    let mut best =
        vec![std::array::from_fn::<_, FLOW_COLUMN_MODES, _>(|_| None::<Solution>); end + 1];
    best[end] = std::array::from_fn(|_| Some(Solution::default()));
    for start in (0..end).rev() {
        let mut selected: [Option<Solution>; FLOW_COLUMN_MODES] = std::array::from_fn(|_| None);
        let mut selected_ends = [0; FLOW_COLUMN_MODES];
        // Enumerate/measure edges once, then share them across the small state set.
        for page in edges(start)? {
            for mode in 0..FLOW_COLUMN_MODES {
                if flow_columns(page.topology).is_some_and(|count| usize::from(count) != mode + 1) {
                    continue;
                }
                let Some(tail) = best.get(page.end).and_then(|tails| tails[mode].as_ref()) else {
                    continue;
                };
                let next = page.end;
                let candidate = tail.prepend(page.clone());
                if selected[mode].as_ref().is_none_or(|current| {
                    candidate.score < current.score
                        || candidate.score == current.score && next > selected_ends[mode]
                }) {
                    selected[mode] = Some(candidate);
                    selected_ends[mode] = next;
                }
            }
        }
        best[start] = selected;
    }
    Ok(std::mem::take(&mut best[0])
        .into_iter()
        .flatten()
        .min_by_key(|solution| solution.score))
}

pub(super) fn gallery_count(groups: &[FlowGroup<'_>]) -> u64 {
    groups
        .iter()
        .flat_map(|g| &g.units)
        .filter(|unit| {
            unit.gallery_item
                && matches!(unit.node.role, SemanticRole::Figure | SemanticRole::Diagram)
        })
        .count() as u64
}

/// Gallery peers have equal semantic weight. Target a balanced load at the minimum
/// possible six-slot page count; unlike a raw count squared, this never rewards
/// splitting a comfortably fitting gallery into extra pages.
pub(super) fn collection_penalty(all: &[FlowGroup<'_>], page: &[FlowGroup<'_>]) -> u64 {
    let total = gallery_count(all);
    if total < 2 {
        return 0;
    }
    let minimum_pages = total.div_ceil(6);
    let error = gallery_count(page)
        .saturating_mul(minimum_pages)
        .abs_diff(total);
    error.saturating_mul(error).saturating_mul(5_000) / minimum_pages.saturating_mul(minimum_pages)
}

pub(super) fn break_penalty(groups: &[FlowGroup<'_>], end: usize) -> u64 {
    let Some((before, after)) = end.checked_sub(1).and_then(|index| {
        Some((
            groups.get(index)?.units.last()?,
            groups.get(end)?.units.first()?,
        ))
    }) else {
        return 0;
    };
    if before.node.id != after.node.id {
        return 0;
    }
    match before.node.content {
        SemanticContent::Text(_) => 2_000,
        SemanticContent::Code(_) => 1_000,
        SemanticContent::Table(_) => 500,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(end: usize, typography: u64, slots: u16) -> CandidatePage {
        CandidatePage {
            end,
            score: CandidateScore {
                typography,
                ..CandidateScore::default()
            },
            topology: TopologyChoice {
                kind: LayoutTopology::FlowColumns,
                slot_count: slots,
            },
            placements: Vec::new(),
        }
    }

    #[test]
    fn pagination_cost_matches_exhaustive_paths_in_small_candidate_graphs() {
        fn exhaustive(graph: &[Vec<CandidatePage>], at: usize, columns: u16) -> Option<u64> {
            if at == graph.len() {
                return Some(0);
            }
            graph[at]
                .iter()
                .filter(|edge| flow_columns(edge.topology).is_none_or(|count| count == columns))
                .filter_map(|edge| {
                    Some(
                        edge.score
                            .demerits()
                            .saturating_add(exhaustive(graph, edge.end, columns)?),
                    )
                })
                .min()
        }
        for seed in 0..32u64 {
            let graph = (0..5usize)
                .map(|at| {
                    ((at + 1)..=5)
                        .map(|end| {
                            edge(
                                end,
                                ((seed + at as u64 * 13 + end as u64 * 7) % 17) * 1000,
                                ((seed + at as u64 + end as u64) % 3 + 1) as u16,
                            )
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            let actual = solve(graph.len(), |at| Ok(graph[at].clone()))
                .unwrap()
                .unwrap();
            assert_eq!(
                Some(actual.score.demerits),
                (1..=3)
                    .filter_map(|columns| exhaustive(&graph, 0, columns))
                    .min()
            );
        }
    }

    #[test]
    fn continued_flow_chooses_one_column_count_for_the_complete_path() {
        let graph = [
            vec![edge(1, 0, 1), edge(1, 1_500, 2)],
            vec![edge(2, 0, 2), edge(2, 3_000, 1)],
        ];
        let actual = solve(2, |at| Ok(graph[at].clone())).unwrap().unwrap();
        assert_eq!(actual.score.demerits, 21_500);
        assert_eq!(
            actual
                .pages
                .iter()
                .map(|page| page.topology.slot_count)
                .collect::<Vec<_>>(),
            [2, 2]
        );
    }

    #[test]
    fn incompatible_continuations_are_not_silently_accepted() {
        let graph = [vec![edge(1, 0, 1)], vec![edge(2, 0, 2)]];
        assert!(solve(2, |at| Ok(graph[at].clone())).unwrap().is_none());
    }

    #[test]
    fn full_width_table_between_flow_pages_preserves_their_common_columns() {
        let mut table = edge(2, 0, 1);
        table.topology.kind = LayoutTopology::TableWide;
        let graph = [
            vec![edge(1, 0, 2)],
            vec![table],
            vec![edge(3, 0, 1), edge(3, 500, 2)],
        ];
        let actual = solve(3, |at| Ok(graph[at].clone())).unwrap().unwrap();
        assert_eq!(actual.score.demerits, 30_500);
        assert_eq!(actual.pages[2].topology.slot_count, 2);
    }

    #[test]
    fn fewer_columns_win_when_readable_type_and_other_geometry_are_equal() {
        let plain = CandidateScore::default();
        let columns = CandidateScore {
            complexity: 10,
            ..plain
        };
        assert!(plain < columns);
        assert!(
            CandidateScore {
                typography: compression_demerits(2800, 2300),
                ..plain
            } > columns
        );
    }

    #[test]
    fn overflow_safe_costs_do_not_wrap_into_an_attractive_candidate() {
        assert_eq!(
            CandidateScore {
                typography: u64::MAX,
                ..CandidateScore::default()
            }
            .demerits(),
            u64::MAX
        );
    }
}
