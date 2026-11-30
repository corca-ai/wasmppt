//! Candidate typography is resolved before geometry is scored or pagination is selected.
use super::*;

pub(super) fn ordinary_body(node: &SemanticNode) -> bool {
    matches!(
        node.role,
        SemanticRole::Prose
            | SemanticRole::List
            | SemanticRole::Code
            | SemanticRole::Quote
            | SemanticRole::Credit
            | SemanticRole::Definition
            | SemanticRole::DefinitionDescription
    ) && matches!(
        node.content,
        SemanticContent::Text(_)
            | SemanticContent::List(_)
            | SemanticContent::Code(_)
            | SemanticContent::Children(_)
    )
}

impl DeckPlanner {
    pub(super) fn fit_assignment<'a>(
        &self,
        request: AssignmentRequest<'_, 'a>,
        measurer: &mut Measurer<'_>,
        candidate_count: &mut usize,
    ) -> Result<Option<FittedCandidate>, PlanError> {
        let generated_body = request.region.generation_frame.is_some()
            && request.region.role == RegionRole::Body
            && request
                .groups
                .iter()
                .flat_map(|g| &g.units)
                .any(|u| ordinary_body(u.node));
        let floor = request
            .region
            .minimum_font_size
            .max(self.policy.readable_floor);
        let preferred = if generated_body {
            request
                .region
                .generation_style
                .body_font_size
                .unwrap_or(self.presentation.typography().1 + 400)
                .max(floor)
        } else {
            request
                .region
                .text_levels
                .first()
                .and_then(|level| level.font_size)
                .unwrap_or(2000)
                .max(floor)
        };
        // For pure text flow, increasing type cannot reduce required height at a
        // fixed lane width. Reject impossible partitions at the floor once rather
        // than spending the entire type ladder on every impossible partition.
        let pure_flow = generated_body
            && request.groups.iter().flat_map(|g| &g.units).all(|u| {
                matches!(
                    u.node.content,
                    SemanticContent::Text(_) | SemanticContent::Code(_)
                )
            });
        let mut floor_fit = None;
        if pure_flow && preferred > floor {
            record_trial(self, measurer, candidate_count)?;
            let mut region = request.region.clone();
            for level in &mut region.text_levels {
                level.font_size = Some(floor);
            }
            let planner = Self {
                candidate_body_size: Some(floor),
                ..self.clone()
            };
            floor_fit = planner.fit_assignment_at_size(
                AssignmentRequest {
                    region: &region,
                    ..request
                },
                measurer,
            )?;
            if floor_fit.is_none() {
                return Ok(None);
            }
        }
        let mut size = preferred;
        loop {
            if size == floor {
                if let Some(mut fitted) = floor_fit.take() {
                    fitted.score.typography = quality::compression_demerits(preferred, size);
                    return Ok(Some(fitted));
                }
            }
            record_trial(self, measurer, candidate_count)?;
            let mut region = request.region.clone();
            let planner = if generated_body {
                for level in &mut region.text_levels {
                    level.font_size = Some(size);
                }
                Self {
                    candidate_body_size: Some(size),
                    ..self.clone()
                }
            } else {
                self.clone()
            };
            let next = AssignmentRequest {
                region: &region,
                ..request
            };
            if let Some(mut fitted) = planner.fit_assignment_at_size(next, measurer)? {
                // All quality costs must describe these exact accepted type choices.
                if generated_body {
                    fitted.score.typography = quality::compression_demerits(preferred, size);
                }
                return Ok(Some(fitted));
            }
            if !generated_body || size <= floor {
                return Ok(None);
            }
            size = size.saturating_sub(self.policy.font_step.max(1)).max(floor);
        }
    }
}

fn record_trial(
    planner: &DeckPlanner,
    measurer: &mut Measurer<'_>,
    count: &mut usize,
) -> Result<(), PlanError> {
    *count = count.saturating_add(1);
    measurer.record_candidate();
    if *count > planner.policy.limits.max_candidate_assignments {
        return Err(error(
            DeckDiagnosticCode::PLAN_WORK_LIMIT,
            "candidate geometry and typography search exceeds the configured bound",
            None,
        ));
    }
    Ok(())
}
