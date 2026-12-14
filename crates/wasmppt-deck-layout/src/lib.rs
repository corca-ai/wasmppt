//! Bounded, deterministic semantic layout and automatic pagination.
//!
//! The planner evaluates a small generic candidate family over template-owned frames. It never
//! depends on a DOM, host font APIs, or a product slide-count limit.

mod advances;
mod cards;
mod flow;
mod measure;
mod ordered;
mod quality;
mod typography;

use quality::{CandidateScore, Solution};

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};

use flow::{FlowError, FlowUnit, build_flow};
use measure::{MeasureError, Measurer, display_math_natural_size, text_line_height};
use sha2::{Digest, Sha256};
use wasmppt_deck::{
    ContentFit, DeckDiagnostic, DeckDiagnosticCode, DeckLimits, DeckPlan, DeckResource, DeckSpec,
    DeckTemplatePlan, DiagnosticSeverity, Emu, EmuRect, FragmentSlice, LayoutTopology,
    LogicalSlide, LogicalSlideKind, MediaPlacement, MediaTextProximity, MediaTextRelation,
    MediaTextSide, PhysicalPage, PixelSize, PlannedFragment, PlannedRegion, PresentationPurpose,
    RegionPlacement, RegionRole, SemanticContent, SemanticNode, SemanticRole, StableId,
    TemplateLayout, TemplateLayoutCapability, TemplateRegion, TopologyChoice, TypeChoice,
    validate_deck_plan, validate_deck_spec,
};

/// Host-resolved advance for one editable inline run, in EMU. Returning `None` retains
/// the ordinary exact-font/observable fallback path. Hosts must use their paint font resolver.
pub type InlineTextMeasurer<'a> = dyn Fn(&str, InlineTextStyle<'_>) -> Option<Emu> + 'a;

#[derive(Clone, Copy, Debug)]
pub struct InlineTextStyle<'a> {
    pub font_size: u32,
    /// Resolved family emitted on the editable run. Script-specific faces are not emitted
    /// by compact composition; the paint resolver selects its script fallback if absent.
    pub typeface: Option<&'a str>,
    pub bold: bool,
    pub italic: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FontFace {
    pub family: String,
    pub face_index: u32,
    pub bytes: Arc<[u8]>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FontCatalog {
    /// Host-provided identity over every exact face available to this planning revision.
    pub identity: [u8; 32],
    pub default_family: Option<String>,
    pub faces: Vec<FontFace>,
}

impl FontCatalog {
    fn font(&self, family: &str) -> Option<&FontFace> {
        self.faces
            .iter()
            .find(|font| font.family.eq_ignore_ascii_case(family))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlannerLimits {
    pub max_font_faces: usize,
    pub max_font_bytes: usize,
    pub max_flow_units: usize,
    pub max_candidate_assignments: usize,
    pub max_candidates_per_position: usize,
    pub max_measurements: usize,
    pub max_dynamic_states: usize,
}

impl Default for PlannerLimits {
    fn default() -> Self {
        Self {
            max_font_faces: 256,
            max_font_bytes: 128 * 1024 * 1024,
            max_flow_units: 100_000,
            max_candidate_assignments: 250_000,
            max_candidates_per_position: 64,
            max_measurements: 1_000_000,
            max_dynamic_states: 100_000,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlannerPolicy {
    pub readable_floor: u32,
    pub readable_media_floor: Emu,
    /// Maximum centered-cover source loss, in thousandths of the source area.
    pub max_cover_crop_per_mille: u16,
    pub font_step: u32,
    pub gap: Emu,
    pub limits: PlannerLimits,
}

impl Default for PlannerPolicy {
    fn default() -> Self {
        Self {
            readable_floor: 1_400,
            readable_media_floor: 1_200_000,
            max_cover_crop_per_mille: 300,
            font_step: 100,
            gap: 114_300,
            limits: PlannerLimits::default(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlanError {
    pub code: DeckDiagnosticCode,
    pub diagnostics: Vec<DeckDiagnostic>,
}

impl fmt::Display for PlanError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = self
            .diagnostics
            .first()
            .map(|diagnostic| diagnostic.message.as_str())
            .unwrap_or("deck planning failed");
        formatter.write_str(message)
    }
}

impl std::error::Error for PlanError {}

/// Actual bounded work performed by one complete planning pass (including failed candidates).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PlannerMetrics {
    pub candidate_assignments: usize,
    pub measurements: usize,
}

#[derive(Clone, Debug, Default)]
pub struct DeckPlanner {
    policy: PlannerPolicy,
    presentation: PresentationPurpose,
    canonical_pair: bool,
    ordered_flow: bool,
    candidate_body_size: Option<u32>,
}

/// Exact invalidation metadata produced by an incremental planning pass.
#[derive(Clone, Debug, PartialEq)]
pub struct IncrementalPlanUpdate {
    pub plan: DeckPlan,
    pub invalidated_logical_slides: Vec<StableId>,
    pub invalidated_previous_pages: Vec<StableId>,
    pub invalidated_pages: Vec<StableId>,
    pub reused_pages: usize,
}

impl DeckPlanner {
    #[must_use]
    pub fn new(policy: PlannerPolicy) -> Self {
        Self {
            policy,
            presentation: PresentationPurpose::default(),
            canonical_pair: false,
            ordered_flow: false,
            candidate_body_size: None,
        }
    }

    pub fn plan(
        &self,
        spec: &DeckSpec,
        template: &DeckTemplatePlan,
        fonts: &FontCatalog,
        contract_limits: &DeckLimits,
    ) -> Result<DeckPlan, PlanError> {
        self.plan_with_inline_measurer(spec, template, fonts, contract_limits, None)
    }

    /// Measure actual candidate/measurement work without changing the physical plan or limits.
    /// Metrics describe this complete pass; they are not retained process-memory measurements.
    pub fn plan_with_metrics(
        &self,
        spec: &DeckSpec,
        template: &DeckTemplatePlan,
        fonts: &FontCatalog,
        contract_limits: &DeckLimits,
    ) -> Result<(DeckPlan, PlannerMetrics), PlanError> {
        let scoped = Self {
            policy: self.policy.clone(),
            presentation: spec.layout.presentation,
            canonical_pair: false,
            ordered_flow: false,
            candidate_body_size: None,
        };
        scoped.plan_internal(spec, template, fonts, contract_limits, None)
    }

    /// Plan with host font measurement for text without exact font bytes. Resolved advances enter
    /// the plan identity; measured plans conservatively use full planning on subsequent edits.
    pub fn plan_with_inline_measurer(
        &self,
        spec: &DeckSpec,
        template: &DeckTemplatePlan,
        fonts: &FontCatalog,
        contract_limits: &DeckLimits,
        inline_measurer: Option<&InlineTextMeasurer<'_>>,
    ) -> Result<DeckPlan, PlanError> {
        let scoped = Self {
            policy: self.policy.clone(),
            presentation: spec.layout.presentation,
            canonical_pair: false,
            ordered_flow: false,
            candidate_body_size: None,
        };
        scoped
            .plan_internal(spec, template, fonts, contract_limits, inline_measurer)
            .map(|(plan, _)| plan)
    }

    fn plan_internal(
        &self,
        spec: &DeckSpec,
        template: &DeckTemplatePlan,
        fonts: &FontCatalog,
        contract_limits: &DeckLimits,
        inline_measurer: Option<&InlineTextMeasurer<'_>>,
    ) -> Result<(DeckPlan, PlannerMetrics), PlanError> {
        validate_planning_inputs(spec, template, fonts, contract_limits, &self.policy)?;

        let mut diagnostics = Vec::new();
        let mut pages = Vec::new();
        let mut failed_slides = Vec::new();
        let mut measurer = Measurer::new(fonts, spec, &self.policy.limits);
        measurer.inline_measurer = inline_measurer;
        measurer.inline_theme = Some(&template.theme);
        for slide in &spec.logical_slides {
            pages.extend(self.plan_or_isolate(
                slide,
                template,
                &mut measurer,
                &mut diagnostics,
                &mut failed_slides,
            )?);
        }
        if pages.len() > contract_limits.max_physical_pages {
            return Err(error(
                DeckDiagnosticCode::PLAN_WORK_LIMIT,
                "planned pages exceed the configured contract bound",
                None,
            ));
        }
        let mut plan = DeckPlan {
            id: plan_id(spec, template, fonts, &self.policy, contract_limits),
            spec_id: spec.id,
            template_id: template.id,
            page_size: template.page_size,
            pages,
            failed_slides,
            diagnostics,
        };
        let metrics = PlannerMetrics {
            measurements: measurer.measurement_count(),
            candidate_assignments: measurer.candidate_count(),
        };
        if inline_measurer.is_some() {
            let mut digest = Sha256::new();
            digest.update(b"wasmppt/host-inline-advances/v1\0");
            digest.update(plan.id.as_bytes());
            digest.update(measurer.inline_digest.into_inner().finalize());
            let bytes: [u8; 32] = digest.finalize().into();
            plan.id = StableId::from_bytes(bytes[..16].try_into().expect("16-byte prefix"));
        }
        let report = validate_deck_plan(spec, template, &plan, contract_limits);
        if !report.is_valid() {
            return Err(PlanError {
                code: report
                    .diagnostics
                    .first()
                    .map(|diagnostic| diagnostic.code)
                    .unwrap_or(DeckDiagnosticCode::PLAN_TARGET_DRIFT),
                diagnostics: report.diagnostics,
            });
        }
        plan.diagnostics.sort_by(|left, right| {
            (left.code.0, left.node_id, &left.message).cmp(&(
                right.code.0,
                right.node_id,
                &right.message,
            ))
        });
        plan.diagnostics.dedup();
        Ok((plan, metrics))
    }

    /// Replan only logical slides whose semantic content or referenced resources changed.
    ///
    /// Reuse is valid only when the caller supplies the same template plan, font catalog,
    /// planner policy, and contract limits that produced `previous_plan`. A mismatch in any
    /// identity falls back to a complete plan so the fast path has an explicit boundary.
    pub fn replan(
        &self,
        previous_spec: &DeckSpec,
        previous_plan: &DeckPlan,
        next_spec: &DeckSpec,
        template: &DeckTemplatePlan,
        fonts: &FontCatalog,
        contract_limits: &DeckLimits,
    ) -> Result<IncrementalPlanUpdate, PlanError> {
        let scoped = Self {
            policy: self.policy.clone(),
            presentation: next_spec.layout.presentation,
            canonical_pair: false,
            ordered_flow: false,
            candidate_body_size: None,
        };
        scoped.replan_internal(
            previous_spec,
            previous_plan,
            next_spec,
            template,
            fonts,
            contract_limits,
        )
    }

    fn replan_internal(
        &self,
        previous_spec: &DeckSpec,
        previous_plan: &DeckPlan,
        next_spec: &DeckSpec,
        template: &DeckTemplatePlan,
        fonts: &FontCatalog,
        contract_limits: &DeckLimits,
    ) -> Result<IncrementalPlanUpdate, PlanError> {
        let expected_previous_id = plan_id(
            previous_spec,
            template,
            fonts,
            &self.policy,
            contract_limits,
        );
        if previous_spec.layout != next_spec.layout
            || !previous_plan.failed_slides.is_empty()
            || previous_plan.id != expected_previous_id
            || previous_plan.spec_id != previous_spec.id
            || previous_plan.template_id != template.id
        {
            let plan = self.plan(next_spec, template, fonts, contract_limits)?;
            return Ok(IncrementalPlanUpdate {
                invalidated_logical_slides: next_spec
                    .logical_slides
                    .iter()
                    .map(|slide| slide.id)
                    .collect(),
                invalidated_previous_pages: previous_plan
                    .pages
                    .iter()
                    .map(|page| page.id)
                    .collect(),
                invalidated_pages: plan.pages.iter().map(|page| page.id).collect(),
                reused_pages: 0,
                plan,
            });
        }

        validate_planning_inputs(next_spec, template, fonts, contract_limits, &self.policy)?;
        let previous_slides = previous_spec
            .logical_slides
            .iter()
            .map(|slide| (slide.id, slide))
            .collect::<BTreeMap<_, _>>();
        let previous_resources = previous_spec
            .resources
            .iter()
            .map(|resource| (resource.id, resource))
            .collect::<BTreeMap<_, _>>();
        let next_resources = next_spec
            .resources
            .iter()
            .map(|resource| (resource.id, resource))
            .collect::<BTreeMap<_, _>>();
        let previous_pages = previous_plan.pages.iter().fold(
            BTreeMap::<StableId, Vec<PhysicalPage>>::new(),
            |mut pages, page| {
                pages
                    .entry(page.logical_slide_id)
                    .or_default()
                    .push(page.clone());
                pages
            },
        );

        let mut diagnostics = Vec::new();
        let mut pages = Vec::new();
        let mut failed_slides = Vec::new();
        let mut invalidated_logical_slides = Vec::new();
        let mut invalidated_previous_pages = Vec::new();
        let mut invalidated_pages = Vec::new();
        let mut reused_pages = 0usize;
        let mut measurer = Measurer::new(fonts, next_spec, &self.policy.limits);
        let mut reused_node_ids = BTreeSet::new();
        let mut reused_page_ids = BTreeSet::new();

        for slide in &next_spec.logical_slides {
            let can_reuse = previous_slides.get(&slide.id).is_some_and(|previous| {
                *previous == slide
                    && referenced_resources_equal(slide, &previous_resources, &next_resources)
            });
            if can_reuse {
                if let Some(previous) = previous_pages.get(&slide.id) {
                    reused_pages = reused_pages.saturating_add(previous.len());
                    reused_page_ids.extend(previous.iter().map(|page| page.id));
                    collect_node_ids(&slide.nodes, &mut reused_node_ids);
                    pages.extend(previous.iter().cloned());
                    continue;
                }
            }

            invalidated_logical_slides.push(slide.id);
            if let Some(previous) = previous_pages.get(&slide.id) {
                invalidated_previous_pages.extend(previous.iter().map(|page| page.id));
            }
            let planned = self.plan_or_isolate(
                slide,
                template,
                &mut measurer,
                &mut diagnostics,
                &mut failed_slides,
            )?;
            invalidated_pages.extend(planned.iter().map(|page| page.id));
            pages.extend(planned);
        }
        for (slide_id, previous) in previous_pages {
            if !next_spec
                .logical_slides
                .iter()
                .any(|slide| slide.id == slide_id)
            {
                invalidated_previous_pages.extend(previous.iter().map(|page| page.id));
            }
        }
        diagnostics.extend(
            previous_plan
                .diagnostics
                .iter()
                .filter(|diagnostic| {
                    diagnostic
                        .node_id
                        .is_some_and(|id| reused_node_ids.contains(&id))
                        || diagnostic
                            .page_id
                            .is_some_and(|id| reused_page_ids.contains(&id))
                })
                .cloned(),
        );
        let mut plan = DeckPlan {
            id: plan_id(next_spec, template, fonts, &self.policy, contract_limits),
            spec_id: next_spec.id,
            template_id: template.id,
            page_size: template.page_size,
            pages,
            failed_slides,
            diagnostics,
        };
        let report = validate_deck_plan(next_spec, template, &plan, contract_limits);
        if !report.is_valid() {
            return Err(PlanError {
                code: report
                    .diagnostics
                    .first()
                    .map(|diagnostic| diagnostic.code)
                    .unwrap_or(DeckDiagnosticCode::PLAN_TARGET_DRIFT),
                diagnostics: report.diagnostics,
            });
        }
        plan.diagnostics.sort_by(|left, right| {
            (left.code.0, left.node_id, &left.message).cmp(&(
                right.code.0,
                right.node_id,
                &right.message,
            ))
        });
        plan.diagnostics.dedup();
        invalidated_logical_slides.sort_unstable();
        invalidated_previous_pages.sort_unstable();
        invalidated_previous_pages.dedup();
        invalidated_pages.sort_unstable();
        invalidated_pages.dedup();
        Ok(IncrementalPlanUpdate {
            plan,
            invalidated_logical_slides,
            invalidated_previous_pages,
            invalidated_pages,
            reused_pages,
        })
    }

    fn purpose_regions(
        &self,
        layout: &TemplateLayout,
        template: &DeckTemplatePlan,
    ) -> Vec<TemplateRegion> {
        let (title, body, floor, _, cover) = self.presentation.typography();
        layout_regions(layout, template)
            .into_iter()
            .cloned()
            .map(|mut region| {
                // Generation bounds are explicit template authorization. Authored custom styles
                // and frames without that metadata remain unchanged.
                if region.generation_frame.is_some() {
                    let size = match region.role {
                        RegionRole::Title
                            if layout.capability == TemplateLayoutCapability::Title =>
                        {
                            cover
                        }
                        RegionRole::Title | RegionRole::Statement => title,
                        _ => body,
                    };
                    let declared_minimum = region.minimum_font_size;
                    region.minimum_font_size = match region.role {
                        RegionRole::Title | RegionRole::Statement => title,
                        _ => floor,
                    };
                    if region.generation_style.body_font_size.is_some() {
                        region.minimum_font_size = declared_minimum.max(1);
                    } else {
                        for level in &mut region.text_levels {
                            level.font_size = Some(size);
                        }
                    }
                }
                region
            })
            .collect()
    }

    fn plan_or_isolate(
        &self,
        slide: &LogicalSlide,
        template: &DeckTemplatePlan,
        measurer: &mut Measurer<'_>,
        diagnostics: &mut Vec<DeckDiagnostic>,
        failed_slides: &mut Vec<StableId>,
    ) -> Result<Vec<PhysicalPage>, PlanError> {
        let result = match select_layout(slide, template) {
            Some(layout) => self.plan_slide(slide, layout, template, measurer, diagnostics),
            None => Err(error(
                DeckDiagnosticCode::PLAN_MISSING_LAYOUT,
                "template has no compatible layout for a logical slide",
                Some(slide.id),
            )),
        };
        match result {
            Err(failure)
                if matches!(
                    failure.code,
                    DeckDiagnosticCode::PLAN_ATOMIC_OVERFLOW
                        | DeckDiagnosticCode::PLAN_MISSING_LAYOUT
                ) =>
            {
                failed_slides.push(slide.id);
                diagnostics.extend(failure.diagnostics);
                Ok(Vec::new())
            }
            other => other,
        }
    }

    fn plan_slide(
        &self,
        slide: &LogicalSlide,
        layout: &TemplateLayout,
        template: &DeckTemplatePlan,
        measurer: &mut Measurer<'_>,
        diagnostics: &mut Vec<DeckDiagnostic>,
    ) -> Result<Vec<PhysicalPage>, PlanError> {
        let (_, body_nodes) = split_headers(&slide.nodes, layout.capability);
        let scoped = Self {
            ordered_flow: ordered::ordered_body_flow(body_nodes),
            canonical_pair: canonical_text_image_pair(body_nodes)
                && !slide
                    .media_text_relations
                    .iter()
                    .any(|relation| relation.explicit_caption),
            ..self.clone()
        };
        let mut reservation = 0;
        let mut candidates = 0;
        let owned = self.purpose_regions(layout, template);
        let regions = owned.iter().collect::<Vec<_>>();
        let (headers, _) = split_headers(&slide.nodes, layout.capability);
        let header_region = headers
            .first()
            .and_then(|node| compatible_region(node, &regions));
        let floor = header_region.map_or(self.policy.readable_floor, |region| {
            if region.minimum_font_size == 0 {
                self.policy.readable_floor
            } else {
                region.minimum_font_size
            }
        });
        let mut font_size = header_region
            .and_then(|region| region.text_levels.first())
            .and_then(|level| level.font_size)
            .unwrap_or(2_400)
            .max(floor);
        loop {
            let mut attempt_diagnostics = Vec::new();
            match scoped.plan_slide_at_size(
                slide,
                layout,
                template,
                measurer,
                &mut attempt_diagnostics,
                SlideAttempt {
                    font_size,
                    title_reservation: reservation,
                    candidates: &mut candidates,
                },
            ) {
                Ok(pages) => {
                    let required = scoped.continuation_title_height(
                        slide,
                        layout,
                        template,
                        measurer,
                        font_size,
                        pages.len(),
                    )?;
                    let accepted_height = headers
                        .first()
                        .and_then(|header| {
                            pages
                                .first()?
                                .regions
                                .iter()
                                .flat_map(|region| &region.fragments)
                                .find(|fragment| fragment.source_node_id == header.id)
                                .map(|fragment| fragment.frame.height)
                        })
                        .unwrap_or(0);
                    // A label whose actual measured height already fits the accepted title
                    // cannot change the body envelope. Only a height increase invalidates it.
                    if required > accepted_height && pages.len() > 1 {
                        reservation = required;
                        continue;
                    }
                    diagnostics.extend(attempt_diagnostics);
                    return Ok(pages);
                }
                Err(failure)
                    if failure.code == DeckDiagnosticCode::PLAN_ATOMIC_OVERFLOW
                        && font_size > floor =>
                {
                    // Once the preferred header frame suffices, shrinking the title cannot
                    // release more body space. Do not repeat an identical pagination search.
                    let can_release_space =
                        if let (Some(node), Some(region)) = (headers.first(), header_region) {
                            region.generation_frame.is_some()
                                || measurer
                                    .measure(
                                        node,
                                        FragmentSlice::Whole,
                                        region,
                                        region.frame,
                                        font_size,
                                        0,
                                    )
                                    .map_err(|failure| measure_error(failure, node.id))?
                                    .height
                                    > region.frame.height
                        } else {
                            false
                        };
                    if !can_release_space {
                        return Err(failure);
                    }
                    font_size = font_size
                        .saturating_sub(self.policy.font_step.max(1))
                        .max(floor);
                    reservation = 0;
                }
                Err(failure) => return Err(failure),
            }
        }
    }

    fn plan_slide_at_size(
        &self,
        slide: &LogicalSlide,
        layout: &TemplateLayout,
        template: &DeckTemplatePlan,
        measurer: &mut Measurer<'_>,
        diagnostics: &mut Vec<DeckDiagnostic>,
        attempt: SlideAttempt<'_>,
    ) -> Result<Vec<PhysicalPage>, PlanError> {
        let SlideAttempt {
            font_size: header_font_size,
            title_reservation,
            candidates,
        } = attempt;
        let mut owned_regions = self.purpose_regions(layout, template);
        let (header_nodes, body_nodes) = split_headers(&slide.nodes, layout.capability);
        if let Some(node) = header_nodes.first() {
            let refs = owned_regions.iter().collect::<Vec<_>>();
            if let Some(header) = compatible_region(node, &refs) {
                let measured = measurer
                    .measure(
                        node,
                        FragmentSlice::Whole,
                        header,
                        header.frame,
                        header_font_size,
                        0,
                    )
                    .map_err(|failure| measure_error(failure, node.id))?;
                let height = if header.generation_frame.is_some() {
                    measured.height.max(title_reservation)
                } else {
                    measured
                        .height
                        .max(title_reservation)
                        .max(header.frame.height)
                };
                let expanded = EmuRect {
                    height,
                    ..header.frame
                };
                if !expanded.is_within(header.generation_frame.unwrap_or(header.frame)) {
                    return Err(error(
                        DeckDiagnosticCode::PLAN_ATOMIC_OVERFLOW,
                        "title cannot fit inside the template generation bounds at this type size",
                        Some(node.id),
                    ));
                }
                let id = header.id;
                let old_bottom = header.frame.y.saturating_add(header.frame.height);
                let delta = height - header.frame.height;
                for region in &mut owned_regions {
                    if region.id == id {
                        region.frame = expanded;
                    } else if region.frame.y >= old_bottom && delta != 0 {
                        let original_bottom = region.frame.y.saturating_add(region.frame.height);
                        let allowed = region.generation_frame.unwrap_or(region.frame);
                        let next_y = region.frame.y.saturating_add(delta).max(allowed.y);
                        region.frame.y = next_y;
                        region.frame.height = original_bottom.saturating_sub(next_y);
                        if let Some(bleed) = &mut region.bleed_frame {
                            // Bleed is its own immutable authorization. A short heading cannot
                            // enlarge it upward beyond the template's declared media envelope.
                            let next_y = bleed.y.saturating_add(delta.max(0));
                            bleed.height =
                                bleed.y.saturating_add(bleed.height).saturating_sub(next_y);
                            bleed.y = next_y;
                        }
                        if !region.frame.is_positive() {
                            return Err(error(
                                DeckDiagnosticCode::PLAN_ATOMIC_OVERFLOW,
                                "title leaves no usable body frame",
                                Some(node.id),
                            ));
                        }
                    }
                }
            }
        }
        let regions = owned_regions.iter().collect::<Vec<_>>();
        let heading = header_nodes
            .iter()
            .find(|node| matches!(node.role, SemanticRole::Title | SemanticRole::Section))
            .map(|node| node.id);
        let mut header_placements = self.place_headers(
            &header_nodes,
            &regions,
            measurer,
            diagnostics,
            header_font_size,
        )?;
        if title_reservation > 0 {
            for planned in &mut header_placements {
                for fragment in &mut planned.fragments {
                    fragment.frame.height = fragment.frame.height.max(title_reservation);
                }
                planned.frame.height = planned.frame.height.max(title_reservation);
            }
        }
        let units = build_flow(
            body_nodes,
            &slide.media_text_relations,
            self.policy.limits.max_flow_units,
        )
        .map_err(|failure| match failure {
            FlowError::UnitLimit => error(
                DeckDiagnosticCode::PLAN_WORK_LIMIT,
                "semantic flow unit count exceeds the configured planning bound",
                Some(slide.id),
            ),
        })?;
        let groups = group_units(&units);
        let primary = primary_region(layout.capability, &regions).ok_or_else(|| {
            error(
                DeckDiagnosticCode::PLAN_MISSING_LAYOUT,
                "selected template layout has no usable primary region",
                Some(slide.id),
            )
        })?;
        if let Some(unit) = units
            .iter()
            .find(|unit| !primary.accepts.contains(&unit.node.role))
        {
            return Err(error(
                DeckDiagnosticCode::PLAN_MISSING_LAYOUT,
                "layout has no compatible body region for this block",
                Some(unit.node.id),
            ));
        }
        let first_page_nodes = header_nodes.iter().map(|node| node.id).collect::<Vec<_>>();
        let body_pages = if groups.is_empty() {
            Vec::new()
        } else {
            let request = PaginationRequest {
                groups: &groups,
                region: primary,
                slide_id: slide.id,
                relations: &slide.media_text_relations,
                first_page_nodes: &first_page_nodes,
                allow_weak_separation: false,
            };
            match self.solve_pages(request, measurer, diagnostics, candidates) {
                Ok(pages) => pages,
                Err(failure)
                    if failure.code == DeckDiagnosticCode::PLAN_ATOMIC_OVERFLOW
                        && slide
                            .media_text_relations
                            .iter()
                            .any(|relation| !relation.explicit_caption) =>
                {
                    // Ordinary related copy may continue after an image-only bleed page when
                    // no cohesive plan exists. Hard captions and all accumulated work stay intact.
                    self.solve_pages(
                        PaginationRequest {
                            allow_weak_separation: true,
                            ..request
                        },
                        measurer,
                        diagnostics,
                        candidates,
                    )?
                }
                Err(failure) => return Err(failure),
            }
        };
        let table_nodes = units
            .iter()
            .filter(|unit| matches!(unit.node.content, SemanticContent::Table(_)))
            .map(|unit| (unit.node.id, unit.node))
            .collect::<BTreeMap<_, _>>();
        let total = body_pages.len().max(1);
        let mut pages = Vec::with_capacity(total);
        for ordinal in 1..=total {
            let body = body_pages.get(ordinal - 1).cloned().unwrap_or_default();
            let mut placements = if ordinal == 1 {
                header_placements.clone()
            } else {
                Vec::new()
            };
            placements.extend(body.regions);
            for placement in &mut placements {
                let Some(region) = regions
                    .iter()
                    .find(|region| region.id == placement.template_region_id)
                else {
                    continue;
                };
                for fragment in &mut placement.fragments {
                    if let Some(node) = table_nodes.get(&fragment.source_node_id) {
                        fragment.table_row_heights = measurer
                            .table_row_heights(
                                node,
                                fragment.slice,
                                region,
                                fragment.frame,
                                fragment.type_choice.font_size,
                                fragment.repeat_table_header_rows,
                            )
                            .map_err(|failure| measure_error(failure, fragment.source_node_id))?;
                    }
                }
            }
            pages.push(PhysicalPage {
                id: slide.id.derive(b"physical-page", ordinal as u32),
                logical_slide_id: slide.id,
                template_layout_id: layout.id,
                topology: body.topology,
                hidden: slide.hidden,
                continuation: wasmppt_deck::Continuation {
                    ordinal: ordinal as u32,
                    total: total as u32,
                    repeated_heading_node_id: (ordinal > 1).then_some(heading).flatten(),
                    label: (total > 1).then(|| format!("{ordinal}/{total}")),
                },
                regions: placements,
            });
        }
        Ok(pages)
    }

    // Measure the actual accepted ordinal/total strings. Synthetic IDs prevent a source-only
    // cache key from reusing the unsuffixed measurement. Reservations only increase, and every
    // measurement/search consumes the original pass budgets, including rejected totals.
    fn continuation_title_height(
        &self,
        slide: &LogicalSlide,
        layout: &TemplateLayout,
        template: &DeckTemplatePlan,
        measurer: &mut Measurer<'_>,
        font_size: u32,
        total: usize,
    ) -> Result<Emu, PlanError> {
        if total <= 1 {
            return Ok(0);
        }
        let regions = self.purpose_regions(layout, template);
        let refs = regions.iter().collect::<Vec<_>>();
        let (headers, _) = split_headers(&slide.nodes, layout.capability);
        let Some(node) = headers.first() else {
            return Ok(0);
        };
        let Some(region) = compatible_region(node, &refs) else {
            return Ok(0);
        };
        let SemanticContent::Text(source) = &node.content else {
            return Ok(0);
        };
        let mut height = 0;
        for ordinal in 1..=total {
            let continuation = wasmppt_deck::Continuation {
                ordinal: ordinal as u32,
                total: total as u32,
                repeated_heading_node_id: None,
                label: Some(format!("{ordinal}/{total}")),
            };
            let mut synthetic = (*node).clone();
            synthetic.id = node.id.derive(
                format!("continuation-title/{total}").as_bytes(),
                ordinal as u32,
            );
            synthetic.content = SemanticContent::Text(continuation.heading_text(source));
            height = height.max(
                measurer
                    .measure(
                        &synthetic,
                        FragmentSlice::Whole,
                        region,
                        region.frame,
                        font_size,
                        0,
                    )
                    .map_err(|failure| measure_error(failure, node.id))?
                    .height,
            );
        }
        Ok(height)
    }

    // Refit only ordinary text lanes after source partitions and topology are accepted. This
    // never introduces a page, changes a hard relation, or resizes a caption/table/formula.
    fn place_headers(
        &self,
        nodes: &[&SemanticNode],
        regions: &[&TemplateRegion],
        measurer: &mut Measurer<'_>,
        diagnostics: &mut Vec<DeckDiagnostic>,
        font_size: u32,
    ) -> Result<Vec<PlannedRegion>, PlanError> {
        let mut placements = Vec::new();
        for node in nodes {
            let Some(region) = compatible_region(node, regions) else {
                return Err(error(
                    DeckDiagnosticCode::PLAN_MISSING_LAYOUT,
                    "template layout has no compatible header region",
                    Some(node.id),
                ));
            };
            let measured = measurer
                .measure(
                    node,
                    FragmentSlice::Whole,
                    region,
                    region.frame,
                    font_size,
                    0,
                )
                .map_err(|failure| measure_error(failure, node.id))?;
            if measured.height > region.frame.height {
                return Err(error(
                    DeckDiagnosticCode::PLAN_ATOMIC_OVERFLOW,
                    "header content exceeds its template frame at the readable floor",
                    Some(node.id),
                ));
            }
            if measured.font_risk {
                diagnostics.push(font_risk(node.id));
            }
            placements.push(planned_region(
                region,
                RegionPlacement::Fixed,
                node,
                FragmentSlice::Whole,
                FragmentPlacement {
                    frame: EmuRect {
                        height: measured.height,
                        ..region.frame
                    },
                    font_size: measured.font_size,
                    media: None,
                    repeat_table_header_rows: 0,
                },
            ));
        }
        Ok(placements)
    }

    fn solve_pages(
        &self,
        request: PaginationRequest<'_, '_>,
        measurer: &mut Measurer<'_>,
        diagnostics: &mut Vec<DeckDiagnostic>,
        candidate_count: &mut usize,
    ) -> Result<Vec<PagePlacement>, PlanError> {
        if request
            .groups
            .len()
            .saturating_add(1)
            .saturating_mul(quality::FLOW_COLUMN_MODES)
            > self.policy.limits.max_dynamic_states
        {
            return Err(error(
                DeckDiagnosticCode::PLAN_WORK_LIMIT,
                "pagination dynamic-state count exceeds the configured bound",
                Some(request.slide_id),
            ));
        }
        // A single page below the two-page lower bound needs no continuation search.
        // Evaluate all whole-page topologies before accepting this shortcut.
        let mut comfortable = None::<Solution>;
        for pattern in Pattern::ALL {
            let Some(candidate) = self.fit_candidate(
                pattern,
                request.groups,
                request.region,
                request.relations,
                measurer,
                candidate_count,
            )?
            else {
                continue;
            };
            if candidate.score.demerits() > quality::PAGE_DEMERITS.saturating_mul(2) {
                continue;
            }
            diagnostics.extend(candidate.font_risks.into_iter().map(font_risk));
            let solution = Solution::default().prepend(CandidatePage {
                end: request.groups.len(),
                score: candidate.score,
                topology: pattern.topology(candidate.slot_count),
                placements: candidate.placements,
            });
            if comfortable
                .as_ref()
                .is_none_or(|current| solution.score < current.score)
            {
                comfortable = Some(solution);
            }
        }
        if let Some(solution) = comfortable {
            return Ok(solution.pages);
        }
        quality::solve(request.groups.len(), |start| {
            self.candidate_pages(request, start, measurer, diagnostics, candidate_count)
        })?
        .map(|solution| solution.pages)
        .ok_or_else(|| {
            error(
                DeckDiagnosticCode::PLAN_ATOMIC_OVERFLOW,
                "atomic content cannot fit any legal candidate at the readable floor",
                Some(request.slide_id),
            )
        })
    }

    fn candidate_pages(
        &self,
        request: PaginationRequest<'_, '_>,
        start: usize,
        measurer: &mut Measurer<'_>,
        diagnostics: &mut Vec<DeckDiagnostic>,
        candidate_count: &mut usize,
    ) -> Result<Vec<CandidatePage>, PlanError> {
        let mut pages = Vec::new();
        for pattern in Pattern::ALL {
            if !pattern.accepts_first(&request.groups[start]) {
                continue;
            }
            for end in start + 1..=request.groups.len() {
                let groups = &request.groups[start..end];
                if !preserves_media_relations(
                    groups,
                    request.relations,
                    request.allow_weak_separation,
                    if start == 0 {
                        request.first_page_nodes
                    } else {
                        &[]
                    },
                ) {
                    // Adding source can restore a missing relation endpoint, so this is not
                    // evidence that larger prefixes cannot fit this topology.
                    continue;
                }
                let Some(mut candidate) = self.fit_candidate(
                    pattern,
                    &request.groups[start..end],
                    request.region,
                    request.relations,
                    measurer,
                    candidate_count,
                )?
                else {
                    if pattern.prefix_closed(&request.groups[start..end], &request.groups[end..]) {
                        break;
                    }
                    continue;
                };
                candidate.score.break_penalty = quality::break_penalty(request.groups, end);
                candidate.score.collection_balance = if self.ordered_flow {
                    0
                } else {
                    quality::collection_penalty(request.groups, groups)
                };
                if start > 0
                    && flow_load(groups) == 1
                    && candidate.demand.saturating_mul(4)
                        < request.region.frame.height.max(0) as u64
                {
                    candidate.score.orphaning = 1;
                }
                diagnostics.extend(candidate.font_risks.into_iter().map(font_risk));
                pages.push(CandidatePage {
                    end,
                    score: candidate.score,
                    topology: pattern.topology(candidate.slot_count),
                    placements: candidate.placements,
                });
                // Retain each column mode at a source end: a cheaper incompatible
                // mode cannot dominate the only continuation with matching columns.
                pages.sort_by_key(|page| {
                    (
                        page.end,
                        quality::flow_columns(page.topology),
                        page.score,
                        page.topology.slot_count,
                    )
                });
                pages.dedup_by_key(|page| (page.end, quality::flow_columns(page.topology)));
                if pages
                    .iter()
                    .map(|page| page.end)
                    .collect::<BTreeSet<_>>()
                    .len()
                    > self.policy.limits.max_candidates_per_position
                {
                    // Keep the furthest endings: physically fitting source should not be forced
                    // onto another page merely because it has many legal break opportunities.
                    let earliest = pages[0].end;
                    pages.retain(|page| page.end != earliest);
                }
            }
        }
        pages.sort_by_key(|page| {
            (
                page.end,
                quality::flow_columns(page.topology),
                page.score,
                page.topology.slot_count,
            )
        });
        // Candidates with the same endpoint and column mode share a tail state.
        // Keep their cheapest edge, preserving the other column modes.
        pages.dedup_by_key(|page| (page.end, quality::flow_columns(page.topology)));
        Ok(pages)
    }

    fn fit_candidate<'a>(
        &self,
        pattern: Pattern,
        groups: &[FlowGroup<'a>],
        region: &TemplateRegion,
        relations: &[MediaTextRelation],
        measurer: &mut Measurer<'_>,
        candidate_count: &mut usize,
    ) -> Result<Option<FittedCandidate>, PlanError> {
        if self.ordered_flow && !matches!(pattern, Pattern::Stack | Pattern::FlowColumns2) {
            return Ok(None);
        }
        let canonical_pair = self.canonical_pair && mixed_media(groups);
        let source_pattern = if groups.first().is_some_and(FlowGroup::is_media) {
            Pattern::MediaStart
        } else {
            Pattern::MediaEnd
        };
        if canonical_pair && pattern != source_pattern {
            return Ok(None);
        }
        let bleed_region = if groups.iter().all(FlowGroup::is_media_only) {
            region.bleed_frame.map(|frame| {
                let mut region = region.clone();
                region.frame = frame;
                // This independent envelope authorizes media, not a text box. Applying the
                // body's text insets here can reject a contained figure that fits the bleed.
                region.margins = wasmppt_deck::TextMargins::default();
                region
            })
        } else {
            None
        };
        let region = bleed_region.as_ref().unwrap_or(region);
        let related_cards = if pattern == Pattern::RelatedCards {
            let Some(cards) = related_media_text_groups(groups, relations) else {
                return Ok(None);
            };
            Some(cards)
        } else {
            None
        };
        let search_groups = related_cards.as_deref().unwrap_or(groups);
        let mut selected = None::<FittedCandidate>;
        for frames in self.frame_variants(pattern, region, search_groups, measurer)? {
            if canonical_pair && (frames.len() != 2 || frames[0].x >= frames[1].x) {
                continue;
            }
            // Reject ineligible topologies before measuring any text. Defer continuous
            // two-column partitions until their geometry-derived frontier is available.
            let structural = (pattern != Pattern::FlowColumns2)
                .then(|| self.ordered_assignments(pattern, search_groups, frames.len(), None));
            if structural.as_ref().is_some_and(Vec::is_empty) {
                continue;
            }
            // An aggregate measurement at the widest lane and type floor is a lower bound:
            // splitting adds line rounding/insets, and narrower lanes cannot reduce demand.
            if search_groups
                .iter()
                .flat_map(|group| &group.units)
                .all(|unit| {
                    matches!(
                        unit.node.content,
                        SemanticContent::Text(_)
                            | SemanticContent::List(_)
                            | SemanticContent::Code(_)
                    )
                })
            {
                let frame = EmuRect {
                    width: frames.iter().map(|frame| frame.width).max().unwrap_or(1),
                    height: region.frame.height,
                    ..region.frame
                };
                let merged = rendering_runs(search_groups, &vec![0; search_groups.len()]);
                let mut height = 0i64;
                for unit in merged.iter().flat_map(|(group, _)| &group.units) {
                    height = height.saturating_add(
                        measurer
                            .measure(
                                unit.node,
                                unit.slice,
                                region,
                                frame,
                                measurer.floor_for_role(
                                    unit.node,
                                    region,
                                    self.policy.readable_floor,
                                ),
                                0,
                            )
                            .map_err(|failure| measure_error(failure, unit.node.id))?
                            .height,
                    );
                }
                if height > frames.iter().map(|frame| frame.height).sum::<i64>() {
                    continue;
                }
            }
            let needs_frontier = match pattern {
                Pattern::FlowColumns2 => {
                    self.ordered_flow
                        || (!search_groups.iter().any(FlowGroup::is_media)
                            && !peer_collection(search_groups))
                }
                Pattern::FlowColumns3 => search_groups.iter().all(FlowGroup::is_code),
                Pattern::WeightedStart | Pattern::WeightedEnd => {
                    have_distinct_nodes(search_groups, 2)
                        && have_distinct_roles(search_groups)
                        && !mixed_media(search_groups)
                }
                _ => false,
            };
            let cuts = needs_frontier
                .then(|| continuous_cut_frontier(search_groups, &frames, region, measurer));
            let assignments = if cuts.is_some() {
                self.ordered_assignments(pattern, search_groups, frames.len(), cuts.as_ref())
            } else {
                structural.unwrap_or_else(|| {
                    self.ordered_assignments(pattern, search_groups, frames.len(), None)
                })
            };
            for assignment in assignments {
                let Some(mut candidate) = self.fit_assignment(
                    AssignmentRequest {
                        pattern,
                        groups: search_groups,
                        region,
                        frames: &frames,
                        assignment: &assignment,
                        relations,
                    },
                    measurer,
                    candidate_count,
                )?
                else {
                    continue;
                };
                candidate.slot_count = frames.len();
                if selected
                    .as_ref()
                    .is_none_or(|current| candidate.score < current.score)
                {
                    selected = Some(candidate);
                }
            }
        }
        Ok(selected)
    }

    fn frame_variants(
        &self,
        pattern: Pattern,
        region: &TemplateRegion,
        groups: &[FlowGroup<'_>],
        measurer: &mut Measurer<'_>,
    ) -> Result<Vec<Vec<EmuRect>>, PlanError> {
        if matches!(
            pattern,
            Pattern::Gallery2 | Pattern::Gallery4 | Pattern::Gallery6 | Pattern::RelatedCards
        ) {
            return Ok(aspect_packed_frame_variants(
                region.frame,
                self.policy.gap,
                groups,
                measurer,
            ));
        }
        if !matches!(pattern, Pattern::MediaStart | Pattern::MediaEnd) {
            let gap = if self.ordered_flow && pattern == Pattern::FlowColumns2 {
                region
                    .generation_style
                    .column_gap
                    .unwrap_or(self.policy.gap)
            } else {
                self.policy.gap
            };
            return Ok(pattern.frame_variants(region.frame, gap, groups.len()));
        }
        // Generated media/text columns reserve an editorial gutter independently of block gaps.
        // Custom templates keep their explicit geometry and the caller's configured gap.
        let column_gap = if region.generation_frame.is_some() {
            region
                .generation_style
                .column_gap
                .unwrap_or(self.policy.gap.max(320_040))
        } else {
            self.policy.gap
        };
        let Some(demand) = media_text_demand(groups, region, measurer)? else {
            let horizontal = |frames: &Vec<EmuRect>| frames[0].y == frames[1].y;
            let mut variants = pattern.frame_variants(region.frame, column_gap, groups.len());
            variants.retain(horizontal);
            variants.extend(
                pattern
                    .frame_variants(region.frame, self.policy.gap, groups.len())
                    .into_iter()
                    .filter(|frames| !horizontal(frames)),
            );
            return Ok(variants);
        };
        Ok(media_text_frame_variants(
            pattern,
            region,
            self.policy.gap,
            column_gap,
            self.policy.readable_media_floor,
            demand,
        ))
    }

    fn fit_assignment_at_size<'a>(
        &self,
        request: AssignmentRequest<'_, 'a>,
        measurer: &mut Measurer<'_>,
    ) -> Result<Option<FittedCandidate>, PlanError> {
        let AssignmentRequest {
            pattern,
            groups,
            region,
            frames,
            assignment,
            relations,
        } = request;
        if assignment.len() != groups.len() || assignment.iter().any(|slot| *slot >= frames.len()) {
            return Ok(None);
        }
        let mut cursors = frames.iter().map(|frame| frame.y).collect::<Vec<_>>();
        let mut placements = Vec::new();
        let mut previous_nodes = vec![None; frames.len()];
        let mut tables_on_page = BTreeSet::new();
        let mut reductions = Vec::new();
        let mut width_loss = 0u64;
        let mut font_risks = BTreeSet::new();
        let rendering_groups = if self.ordered_flow {
            ordered::rendering_groups(groups, assignment, relations)
        } else {
            rendering_runs(groups, assignment)
        };
        for (group, slot) in &rendering_groups {
            let slot = *slot;
            if !pattern.accepts_group(group, slot) {
                return Ok(None);
            }
            if matches!(pattern, Pattern::MediaStart | Pattern::MediaEnd)
                && frames.len() == 2
                && frames[0].y == frames[1].y
                && !group.units.iter().any(|unit| {
                    matches!(
                        unit.node.content,
                        SemanticContent::Image(_) | SemanticContent::Svg(_)
                    )
                })
                && region
                    .generation_style
                    .min_text_width_percent
                    .is_some_and(|percent| {
                        i128::from(frames[slot].width) * 100
                            < i128::from(region.frame.width) * i128::from(percent)
                    })
            {
                return Ok(None);
            }
            let Some(fitted) = self.fit_group(
                group,
                &FitTarget {
                    pattern,
                    region,
                    frames,
                    lane: slot,
                    y: cursors[slot].saturating_add(
                        self.block_gap(
                            region,
                            previous_nodes[slot],
                            group.units.first().map(|unit| unit.node),
                            relations,
                        )
                        .saturating_sub(self.policy.gap),
                    ),
                    relations,
                    tables_on_page: &tables_on_page,
                    center_single_statement: groups.len() == 1,
                },
                measurer,
            )?
            else {
                return Ok(None);
            };
            for placement in &fitted.placements {
                if matches!(placement.node.content, SemanticContent::Table(_)) {
                    tables_on_page.insert(placement.node.id);
                }
                if placement.font_risk {
                    font_risks.insert(placement.node.id);
                }
                reductions.push(placement.reduction);
                width_loss = width_loss.saturating_add(placement.width_penalty);
                push_coalesced_region(
                    &mut placements,
                    planned_region(
                        region,
                        RegionPlacement::Slot(slot as u16),
                        placement.node,
                        placement.slice,
                        FragmentPlacement {
                            frame: placement.frame,
                            font_size: placement.font_size,
                            media: placement.media,
                            repeat_table_header_rows: placement.repeat_table_header_rows,
                        },
                    ),
                );
            }
            cursors[slot] = fitted.bottom.saturating_add(self.policy.gap);
            previous_nodes[slot] = group.units.last().map(|unit| unit.node);
        }
        let alignment_loss = normalize_matching_media(
            groups,
            &mut placements,
            region.generation_style.media_alignment,
        );
        let score = candidate_score(CandidateScoreInput {
            pattern,
            groups,
            frames,
            cursors: &cursors,
            reductions: &reductions,
            width_loss,
            alignment_loss,
            relation_loss: relation_penalty(relations, &placements, region.frame),
            font_step: self.policy.font_step,
        });
        let demand = placements
            .iter()
            .flat_map(|region| &region.fragments)
            .map(|fragment| {
                let width = u64::try_from(fragment.frame.width.max(0)).unwrap_or(u64::MAX);
                let height = u64::try_from(fragment.frame.height.max(0)).unwrap_or(u64::MAX);
                width
                    .saturating_mul(height)
                    .checked_div(u64::try_from(region.frame.width.max(1)).unwrap_or(u64::MAX))
                    .unwrap_or(u64::MAX)
            })
            .sum();
        Ok(Some(FittedCandidate {
            placements,
            score,
            demand,
            slot_count: frames.len(),
            font_risks: font_risks.into_iter().collect(),
        }))
    }

    fn block_gap(
        &self,
        region: &TemplateRegion,
        before: Option<&SemanticNode>,
        after: Option<&SemanticNode>,
        relations: &[MediaTextRelation],
    ) -> Emu {
        let (Some(before), Some(after)) = (before, after) else {
            // A sentinel gap is added then removed by the shared fitting loop.
            return self.policy.gap;
        };
        let style = region.generation_style;
        let ordinary = style.block_gap.unwrap_or(self.policy.gap);
        let (caption, subject) = if after.role == SemanticRole::Caption {
            (after, before)
        } else {
            (before, after)
        };
        let explicit = relations
            .iter()
            .filter(|relation| relation.explicit_caption && relation.text_node_id == caption.id);
        let has_explicit = explicit.clone().next().is_some();
        let caption_pair = caption.role == SemanticRole::Caption
            && (explicit
                .clone()
                .any(|relation| relation.media_node_id == subject.id)
                || !has_explicit
                    && after.role == SemanticRole::Caption
                    && matches!(
                        before.role,
                        SemanticRole::Figure
                            | SemanticRole::Chart
                            | SemanticRole::Diagram
                            | SemanticRole::DisplayMath
                    ));
        if caption_pair {
            style.caption_gap.unwrap_or(self.policy.gap)
        } else if before.role == SemanticRole::DisplayMath
            || after.role == SemanticRole::DisplayMath
        {
            style.math_gap.unwrap_or(ordinary).max(ordinary)
        } else {
            ordinary
        }
    }

    fn fit_group<'a>(
        &self,
        group: &FlowGroup<'a>,
        target: &FitTarget<'_>,
        measurer: &mut Measurer<'_>,
    ) -> Result<Option<FittedGroup<'a>>, PlanError> {
        let Some(lane_frame) = target.frames.get(target.lane).copied() else {
            return Ok(None);
        };
        let initial_size = target
            .region
            .text_levels
            .first()
            .and_then(|level| level.font_size)
            .unwrap_or(2_000)
            .max(
                target
                    .region
                    .minimum_font_size
                    .max(self.policy.readable_floor),
            );
        if let Some((node, slice)) = contiguous_table_group(group) {
            return self.fit_table_group(node, slice, lane_frame, initial_size, target, measurer);
        }
        if let Some(fitted) = self.fit_section_media_prefix(group, target, measurer)? {
            return Ok(Some(fitted));
        }
        if let Some(fitted) =
            self.fit_inline_math_group(group, lane_frame, initial_size, target, measurer)?
        {
            return Ok(Some(fitted));
        }
        if let Some(fitted) =
            self.fit_multi_image_group(group, lane_frame, initial_size, target, measurer)?
        {
            return Ok(Some(fitted));
        }
        if let Some(fitted) = self.fit_extreme_portrait_media_text_group(
            group,
            lane_frame,
            initial_size,
            target,
            measurer,
        )? {
            return Ok(Some(fitted));
        }
        let mut font_size = initial_size;
        loop {
            let mut cursor = target.y;
            let mut placements = Vec::new();
            let mut tables_on_page = target.tables_on_page.clone();
            let mut overflow = false;
            for (unit_index, unit) in group.units.iter().enumerate() {
                let frame = EmuRect {
                    x: lane_frame.x,
                    y: cursor,
                    width: lane_frame.width,
                    height: lane_frame
                        .y
                        .saturating_add(lane_frame.height)
                        .saturating_sub(cursor),
                };
                let measurement_frame = if unit_index + 1 < group.units.len()
                    && matches!(
                        unit.node.role,
                        SemanticRole::Figure | SemanticRole::Chart | SemanticRole::Diagram
                    ) {
                    let mut reserved = 0i64;
                    for (offset, following) in group.units[unit_index + 1..].iter().enumerate() {
                        if matches!(
                            following.node.content,
                            SemanticContent::Text(_)
                                | SemanticContent::List(_)
                                | SemanticContent::Code(_)
                                | SemanticContent::Table(_)
                        ) {
                            let size = measurer.font_size_for_role(
                                following.node,
                                target.region,
                                font_size,
                            );
                            reserved = reserved
                                .saturating_add(
                                    measurer
                                        .measure(
                                            following.node,
                                            following.slice,
                                            target.region,
                                            frame,
                                            size,
                                            0,
                                        )
                                        .map_err(|failure| {
                                            measure_error(failure, following.node.id)
                                        })?
                                        .height,
                                )
                                .saturating_add(self.block_gap(
                                    target.region,
                                    Some(group.units[unit_index + offset].node),
                                    Some(following.node),
                                    target.relations,
                                ));
                        }
                    }
                    EmuRect {
                        height: frame.height.saturating_sub(reserved),
                        ..frame
                    }
                } else {
                    frame
                };
                let intrinsic_size = measurer.intrinsic_size(unit.node);
                let preferred_fit = content_fit(target.pattern, unit.node, unit.gallery_item);
                let fit = match (preferred_fit, intrinsic_size) {
                    (ContentFit::Cover, Some(size))
                        if cover_crop_penalty(
                            size,
                            inset_frame(measurement_frame, target.region.margins),
                        ) > u64::from(self.policy.max_cover_crop_per_mille) =>
                    {
                        ContentFit::Contain
                    }
                    _ => preferred_fit,
                };
                if matches!(
                    unit.node.content,
                    SemanticContent::Image(_) | SemanticContent::Svg(_)
                ) && intrinsic_size.is_none()
                {
                    overflow = true;
                    break;
                }
                let repeat_table_header_rows =
                    repeated_table_header_rows(unit.node, unit.slice, &tables_on_page);
                if matches!(unit.node.content, SemanticContent::Table(_)) {
                    tables_on_page.insert(unit.node.id);
                }
                let measured = measurer
                    .measure(
                        unit.node,
                        unit.slice,
                        target.region,
                        measurement_frame,
                        measurer.font_size_for_role(unit.node, target.region, font_size),
                        repeat_table_header_rows,
                    )
                    .map_err(|failure| measure_error(failure, unit.node.id))?;
                let usable_width = frame
                    .width
                    .saturating_sub(target.region.margins.left)
                    .saturating_sub(target.region.margins.right)
                    .max(1);
                if intrinsic_size.is_none() && measured.width.min > usable_width {
                    overflow = true;
                    break;
                }
                if fit == ContentFit::Contain
                    && intrinsic_size.is_none()
                    && measured.height > measurement_frame.height
                {
                    overflow = true;
                    break;
                }
                let media_slot = if unit.node.role == SemanticRole::DisplayMath {
                    intrinsic_size.map(|size| {
                        display_math_slot(
                            inset_frame(measurement_frame, target.region.margins),
                            size,
                            font_size,
                            target.region.generation_style.math_alignment,
                            target.center_single_statement
                                && group.units.len() == 1
                                && target.region.role == RegionRole::Statement,
                        )
                    })
                } else {
                    Some(inset_frame(measurement_frame, target.region.margins))
                };
                let media = intrinsic_size.and_then(|size| match fit {
                    ContentFit::Contain => MediaPlacement::contain(media_slot?, size),
                    ContentFit::Cover => MediaPlacement::cover(media_slot?, size),
                    ContentFit::None => None,
                });
                let media_whitespace = media.map_or(0, contain_whitespace_penalty);
                let alignment = if unit.node.role == SemanticRole::DisplayMath {
                    target.region.generation_style.math_alignment
                } else {
                    target.region.generation_style.media_alignment
                };
                let media = media.and_then(|placement| {
                    if placement.fit == ContentFit::Contain {
                        contain_aligned(placement.slot, placement.source_size, alignment)
                    } else {
                        Some(placement)
                    }
                });
                if unit.node.role != SemanticRole::DisplayMath
                    && media.is_some_and(|placement| {
                        placement
                            .visible_frame
                            .width
                            .min(placement.visible_frame.height)
                            < self.policy.readable_media_floor
                    })
                {
                    overflow = true;
                    break;
                }
                let fragment_frame = media.map_or_else(
                    || EmuRect {
                        height: measured.height,
                        ..frame
                    },
                    |media| media.visible_frame,
                );
                if !fragment_frame.is_within(lane_frame) {
                    overflow = true;
                    break;
                }
                placements.push(FittedPlacement {
                    node: unit.node,
                    slice: unit.slice,
                    frame: fragment_frame,
                    font_size: measured.font_size,
                    reduction: if intrinsic_size.is_some() {
                        0
                    } else {
                        measurer
                            .font_size_for_role(unit.node, target.region, initial_size)
                            .saturating_sub(measured.font_size)
                    },
                    width_penalty: if intrinsic_size.is_some() {
                        0
                    } else {
                        width_penalty(
                            measured.width.preferred.min(measured.width.max),
                            usable_width,
                        )
                    }
                    .saturating_add(
                        intrinsic_size
                            .filter(|_| fit == ContentFit::Cover)
                            .map_or(0, |size| cover_crop_penalty(size, fragment_frame)),
                    )
                    .saturating_add(media_whitespace),
                    font_risk: measured.font_risk,
                    media,
                    repeat_table_header_rows,
                });
                let occupied = media.map_or(fragment_frame, |placement| placement.slot);
                cursor = occupied
                    .y
                    .saturating_add(occupied.height)
                    .saturating_add(if fit == ContentFit::None {
                        0
                    } else {
                        target.region.margins.bottom
                    })
                    .saturating_add(self.block_gap(
                        target.region,
                        Some(unit.node),
                        group.units.get(unit_index + 1).map(|next| next.node),
                        target.relations,
                    ));
            }
            if !overflow {
                return Ok(Some(FittedGroup {
                    placements,
                    bottom: cursor.saturating_sub(self.policy.gap),
                }));
            }
            if self.candidate_body_size.is_some()
                || font_size
                    <= target
                        .region
                        .minimum_font_size
                        .max(self.policy.readable_floor)
            {
                return Ok(None);
            }
            font_size = font_size.saturating_sub(self.policy.font_step.max(1)).max(
                target
                    .region
                    .minimum_font_size
                    .max(self.policy.readable_floor),
            );
        }
    }

    fn fit_inline_math_group<'a>(
        &self,
        group: &FlowGroup<'a>,
        lane_frame: EmuRect,
        initial_size: u32,
        target: &FitTarget<'_>,
        measurer: &mut Measurer<'_>,
    ) -> Result<Option<FittedGroup<'a>>, PlanError> {
        let marker = group.units.first().filter(|unit| {
            matches!(&unit.node.content, SemanticContent::List(list)
                if list.items.len() == 1 && list.items[0].blocks.is_empty()
                    && list.items[0].children.is_empty())
        });
        let inline_units = if marker.is_some() {
            &group.units[1..]
        } else {
            group.units.as_slice()
        };
        let inline_role = inline_units.first().map(|unit| unit.node.role);
        let inline = inline_units.len() > 1
            && inline_role
                .is_some_and(|role| matches!(role, SemanticRole::Prose | SemanticRole::Subtitle))
            && inline_units
                .iter()
                .any(|unit| matches!(unit.node.content, SemanticContent::Svg(_)))
            && inline_units.iter().all(|unit| {
                Some(unit.node.role) == inline_role
                    && matches!(
                        unit.node.content,
                        SemanticContent::Text(_) | SemanticContent::Svg(_)
                    )
            });
        if !inline {
            return Ok(None);
        }

        let remaining = EmuRect {
            y: target.y,
            height: lane_frame
                .y
                .saturating_add(lane_frame.height)
                .saturating_sub(target.y),
            ..lane_frame
        };
        let content = inset_frame(remaining, target.region.margins);
        if !content.is_positive() {
            return Ok(None);
        }

        let mut font_size = initial_size;
        loop {
            let line_height = text_line_height(font_size);
            let marker_width = marker.map_or(0, |_| {
                wasmppt_deck::list_paragraph_indentation(target.region, 0, true)
                    .0
                    .max(i64::from(font_size).saturating_mul(127))
            });
            let inline_width = content.width.saturating_sub(marker_width);
            if inline_width <= 0 {
                return Ok(None);
            }
            let inline_x = content.x.saturating_add(marker_width);
            let mut items = Vec::with_capacity(inline_units.len());
            let mut failed = false;
            for unit in inline_units {
                let measured = measurer
                    .measure(
                        unit.node,
                        unit.slice,
                        target.region,
                        remaining,
                        font_size,
                        0,
                    )
                    .map_err(|failure| measure_error(failure, unit.node.id))?;
                let intrinsic = measurer.intrinsic_size(unit.node);
                let (width, height, leading_space) = if let Some(size) = intrinsic {
                    let natural = display_math_natural_size(size, font_size);
                    (natural.width, natural.height, 0)
                } else {
                    let leading_space = measurer.inline_leading_space_width(
                        unit.node,
                        unit.slice,
                        target.region,
                        font_size,
                    );
                    (
                        measurer
                            .inline_text_width(unit.node, unit.slice, target.region, font_size)
                            .min(inline_width)
                            .saturating_add(leading_space),
                        line_height,
                        leading_space,
                    )
                };
                if width <= 0 || height <= 0 || width.saturating_sub(leading_space) > inline_width {
                    failed = true;
                    break;
                }
                items.push((unit, measured, intrinsic, width, height, leading_space));
            }

            if !failed {
                let mut lines = Vec::<(usize, usize, Emu, Emu)>::new();
                let mut line_start = 0usize;
                let mut line_width: Emu = 0;
                let mut line_height_max: Emu = 0;
                for (index, (_, _, _, width, height, leading_space)) in items.iter().enumerate() {
                    let packed_width = if line_width == 0 {
                        width.saturating_sub(*leading_space).max(1)
                    } else {
                        *width
                    };
                    if line_width > 0 && line_width.saturating_add(packed_width) > inline_width {
                        lines.push((line_start, index, line_width, line_height_max));
                        line_start = index;
                        line_width = 0;
                        line_height_max = 0;
                    }
                    let packed_width = if line_width == 0 {
                        width.saturating_sub(*leading_space).max(1)
                    } else {
                        *width
                    };
                    line_width = line_width.saturating_add(packed_width);
                    line_height_max = line_height_max.max(*height);
                }
                lines.push((line_start, items.len(), line_width, line_height_max));

                let inline_line_gap = line_height / 5;
                let total_height = lines
                    .iter()
                    .enumerate()
                    .fold(0i64, |height, (index, line)| {
                        height
                            .saturating_add(line.3)
                            .saturating_add(if index + 1 < lines.len() {
                                inline_line_gap
                            } else {
                                0
                            })
                    });
                if total_height <= content.height {
                    let mut placements = Vec::with_capacity(group.units.len());
                    if let Some(marker) = marker {
                        let first_row_height = lines.first().map_or(line_height, |line| line.3);
                        placements.push(FittedPlacement {
                            node: marker.node,
                            slice: marker.slice,
                            frame: EmuRect {
                                x: content.x,
                                y: content.y.saturating_add(
                                    first_row_height.saturating_sub(line_height) / 2,
                                ),
                                width: marker_width,
                                height: line_height,
                            },
                            font_size,
                            reduction: initial_size.saturating_sub(font_size),
                            width_penalty: 0,
                            font_risk: false,
                            media: None,
                            repeat_table_header_rows: 0,
                        });
                    }
                    let mut y = content.y;
                    for (start, end, _, row_height) in lines {
                        let mut x = inline_x;
                        for (unit, measured, intrinsic, width, height, leading_space) in
                            &items[start..end]
                        {
                            let at_line_start = x == inline_x;
                            let visible_width = width.saturating_sub(*leading_space).max(1);
                            let gap = if at_line_start { 0 } else { *leading_space };
                            let slot = EmuRect {
                                x: x.saturating_add(gap),
                                y: y.saturating_add(row_height.saturating_sub(*height) / 2),
                                width: visible_width,
                                height: *height,
                            };
                            let media =
                                intrinsic.and_then(|size| MediaPlacement::contain(slot, size));
                            let frame = media.map_or(slot, |placement| placement.visible_frame);
                            placements.push(FittedPlacement {
                                node: unit.node,
                                slice: unit.slice,
                                frame,
                                font_size: measured.font_size,
                                reduction: initial_size.saturating_sub(measured.font_size),
                                width_penalty: 0,
                                font_risk: measured.font_risk,
                                media,
                                repeat_table_header_rows: 0,
                            });
                            x = x.saturating_add(visible_width).saturating_add(gap);
                        }
                        y = y.saturating_add(row_height).saturating_add(inline_line_gap);
                    }
                    return Ok(Some(FittedGroup {
                        placements,
                        bottom: content.y.saturating_add(total_height),
                    }));
                }
            }

            if self.candidate_body_size.is_some()
                || font_size
                    <= target
                        .region
                        .minimum_font_size
                        .max(self.policy.readable_floor)
            {
                return Ok(None);
            }
            font_size = font_size.saturating_sub(self.policy.font_step.max(1)).max(
                target
                    .region
                    .minimum_font_size
                    .max(self.policy.readable_floor),
            );
        }
    }

    fn fit_extreme_portrait_media_text_group<'a>(
        &self,
        group: &FlowGroup<'a>,
        lane_frame: EmuRect,
        initial_size: u32,
        target: &FitTarget<'_>,
        measurer: &mut Measurer<'_>,
    ) -> Result<Option<FittedGroup<'a>>, PlanError> {
        let [media_unit, text_unit] = group.units.as_slice() else {
            return Ok(None);
        };
        if !matches!(text_unit.node.content, SemanticContent::Text(_))
            || !matches!(
                media_unit.node.role,
                SemanticRole::Figure | SemanticRole::Chart | SemanticRole::Diagram
            )
        {
            return Ok(None);
        }
        let Some(source_size) = measurer.intrinsic_size(media_unit.node) else {
            return Ok(None);
        };
        if u64::from(source_size.height) <= u64::from(source_size.width).saturating_mul(2) {
            return Ok(None);
        }
        let remaining = EmuRect {
            x: lane_frame.x,
            y: target.y,
            width: lane_frame.width,
            height: lane_frame
                .y
                .saturating_add(lane_frame.height)
                .saturating_sub(target.y),
        };
        if !remaining.is_positive() {
            return Ok(None);
        }
        let margins = target.region.margins;
        let caption_size = measurer.font_size_for_role(text_unit.node, target.region, initial_size);
        let caption_height = measurer
            .measure(
                text_unit.node,
                text_unit.slice,
                target.region,
                remaining,
                caption_size,
                0,
            )
            .map_err(|failure| measure_error(failure, text_unit.node.id))?
            .height;
        let block_gap = self.block_gap(
            target.region,
            Some(media_unit.node),
            Some(text_unit.node),
            target.relations,
        );
        let column_gap = target
            .region
            .generation_style
            .column_gap
            .unwrap_or(self.policy.gap);
        let stacked_slot = inset_frame(
            EmuRect {
                height: remaining
                    .height
                    .saturating_sub(caption_height)
                    .saturating_sub(block_gap),
                ..remaining
            },
            margins,
        );
        let Some(stacked) = MediaPlacement::contain(stacked_slot, source_size) else {
            return Ok(None);
        };
        if stacked
            .visible_frame
            .width
            .min(stacked.visible_frame.height)
            >= self.policy.readable_media_floor
        {
            return Ok(None);
        }

        let horizontal_margins = margins.left.saturating_add(margins.right);
        let vertical_margins = margins.top.saturating_add(margins.bottom);
        let usable_height = remaining.height.saturating_sub(vertical_margins).max(1);
        let visible_width = usable_height
            .saturating_mul(i64::from(source_size.width))
            .saturating_add(i64::from(source_size.height).saturating_sub(1))
            .checked_div(i64::from(source_size.height).max(1))
            .unwrap_or(1)
            .max(self.policy.readable_media_floor);
        let media_width = visible_width.saturating_add(horizontal_margins);
        if media_width.saturating_add(column_gap) >= remaining.width {
            return Ok(None);
        }
        let frames = split_pair(remaining, column_gap, media_width, true);
        let Some(media) = contain_aligned(
            inset_frame(frames[0], margins),
            source_size,
            target.region.generation_style.media_alignment,
        ) else {
            return Ok(None);
        };
        if media.visible_frame.width.min(media.visible_frame.height)
            < self.policy.readable_media_floor
        {
            return Ok(None);
        }

        let text_frame = frames[1];
        let usable_text_width = text_frame.width.saturating_sub(horizontal_margins).max(1);
        let initial_size = caption_size;
        let floor =
            measurer.floor_for_role(text_unit.node, target.region, self.policy.readable_floor);
        let mut font_size = initial_size;
        loop {
            let measured = measurer
                .measure(
                    text_unit.node,
                    text_unit.slice,
                    target.region,
                    text_frame,
                    font_size,
                    0,
                )
                .map_err(|failure| measure_error(failure, text_unit.node.id))?;
            if measured.width.min <= usable_text_width && measured.height <= text_frame.height {
                let text_bounds = EmuRect {
                    height: measured.height,
                    ..text_frame
                };
                return Ok(Some(FittedGroup {
                    placements: vec![
                        FittedPlacement {
                            node: media_unit.node,
                            slice: media_unit.slice,
                            frame: media.visible_frame,
                            font_size: 0,
                            reduction: 0,
                            width_penalty: contain_whitespace_penalty(media),
                            font_risk: false,
                            media: Some(media),
                            repeat_table_header_rows: 0,
                        },
                        FittedPlacement {
                            node: text_unit.node,
                            slice: text_unit.slice,
                            frame: text_bounds,
                            font_size: measured.font_size,
                            reduction: initial_size.saturating_sub(measured.font_size),
                            width_penalty: width_penalty(
                                measured.width.preferred.min(measured.width.max),
                                usable_text_width,
                            ),
                            font_risk: measured.font_risk,
                            media: None,
                            repeat_table_header_rows: 0,
                        },
                    ],
                    bottom: media
                        .visible_frame
                        .y
                        .saturating_add(media.visible_frame.height)
                        .max(text_bounds.y.saturating_add(text_bounds.height)),
                }));
            }
            if self.candidate_body_size.is_some() || font_size <= floor {
                return Ok(None);
            }
            font_size = font_size
                .saturating_sub(self.policy.font_step.max(1))
                .max(floor);
        }
    }

    fn fit_table_group<'a>(
        &self,
        node: &'a SemanticNode,
        slice: FragmentSlice,
        lane_frame: EmuRect,
        initial_size: u32,
        target: &FitTarget<'_>,
        measurer: &mut Measurer<'_>,
    ) -> Result<Option<FittedGroup<'a>>, PlanError> {
        let frame = EmuRect {
            y: target.y,
            height: lane_frame
                .y
                .saturating_add(lane_frame.height)
                .saturating_sub(target.y),
            ..lane_frame
        };
        let usable_width = frame
            .width
            .saturating_sub(target.region.margins.left)
            .saturating_sub(target.region.margins.right)
            .max(1);
        let repeat_table_header_rows =
            repeated_table_header_rows(node, slice, target.tables_on_page);
        let initial_size = measurer.font_size_for_role(node, target.region, initial_size);
        let mut font_size = initial_size;
        loop {
            let measured = measurer
                .measure(
                    node,
                    slice,
                    target.region,
                    frame,
                    font_size,
                    repeat_table_header_rows,
                )
                .map_err(|failure| measure_error(failure, node.id))?;
            let fitted_width = measured
                .width
                .preferred
                .saturating_add(target.region.margins.left)
                .saturating_add(target.region.margins.right)
                .min(frame.width)
                .max(1);
            let fitted_frame = EmuRect {
                width: fitted_width,
                ..frame
            };
            let measured = measurer
                .measure(
                    node,
                    slice,
                    target.region,
                    fitted_frame,
                    font_size,
                    repeat_table_header_rows,
                )
                .map_err(|failure| measure_error(failure, node.id))?;
            let fragment_frame = EmuRect {
                height: measured.height,
                ..fitted_frame
            };
            if measured.width.min <= usable_width && fragment_frame.is_within(lane_frame) {
                return Ok(Some(FittedGroup {
                    placements: vec![FittedPlacement {
                        node,
                        slice,
                        frame: fragment_frame,
                        font_size: measured.font_size,
                        reduction: initial_size.saturating_sub(measured.font_size),
                        width_penalty: width_penalty(
                            measured.width.preferred.min(measured.width.max),
                            usable_width,
                        ),
                        font_risk: measured.font_risk,
                        media: None,
                        repeat_table_header_rows,
                    }],
                    bottom: fragment_frame.y.saturating_add(fragment_frame.height),
                }));
            }
            if self.candidate_body_size.is_some()
                || font_size
                    <= target
                        .region
                        .minimum_font_size
                        .max(self.policy.readable_floor)
            {
                return Ok(None);
            }
            font_size = font_size.saturating_sub(self.policy.font_step.max(1)).max(
                target
                    .region
                    .minimum_font_size
                    .max(self.policy.readable_floor),
            );
        }
    }
}

fn contiguous_table_group<'a>(group: &FlowGroup<'a>) -> Option<(&'a SemanticNode, FragmentSlice)> {
    let first = group.units.first()?;
    let FragmentSlice::TableRows {
        start,
        end: mut previous_end,
    } = first.slice
    else {
        return None;
    };
    for unit in group.units.iter().skip(1) {
        let FragmentSlice::TableRows { start, end } = unit.slice else {
            return None;
        };
        if unit.node.id != first.node.id || start != previous_end {
            return None;
        }
        previous_end = end;
    }
    Some((
        first.node,
        FragmentSlice::TableRows {
            start,
            end: previous_end,
        },
    ))
}

fn validate_planning_inputs(
    spec: &DeckSpec,
    template: &DeckTemplatePlan,
    fonts: &FontCatalog,
    contract_limits: &DeckLimits,
    policy: &PlannerPolicy,
) -> Result<(), PlanError> {
    let font_bytes = fonts
        .faces
        .iter()
        .map(|face| face.bytes.len())
        .try_fold(0usize, usize::checked_add);
    if fonts.faces.len() > policy.limits.max_font_faces
        || font_bytes.is_none_or(|bytes| bytes > policy.limits.max_font_bytes)
    {
        return Err(error(
            DeckDiagnosticCode::PLAN_WORK_LIMIT,
            "font catalog exceeds the configured planning bound",
            None,
        ));
    }
    let report = validate_deck_spec(spec, contract_limits);
    if !report.is_valid() {
        return Err(PlanError {
            code: DeckDiagnosticCode::INVALID_SEMANTIC_CONTENT,
            diagnostics: report.diagnostics,
        });
    }
    if template.layouts.is_empty()
        || template.regions.is_empty()
        || template
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
    {
        return Err(error(
            DeckDiagnosticCode::PLAN_MISSING_LAYOUT,
            "cannot plan with an invalid template profile",
            None,
        ));
    }
    Ok(())
}

fn referenced_resources_equal(
    slide: &LogicalSlide,
    previous: &BTreeMap<StableId, &DeckResource>,
    next: &BTreeMap<StableId, &DeckResource>,
) -> bool {
    let mut ids = BTreeSet::new();
    collect_resource_ids(&slide.nodes, &mut ids);
    ids.into_iter().all(|id| previous.get(&id) == next.get(&id))
}

fn collect_resource_ids(nodes: &[SemanticNode], output: &mut BTreeSet<StableId>) {
    for node in nodes {
        match &node.content {
            SemanticContent::Text(text) => output.extend(
                text.runs
                    .iter()
                    .filter_map(|run| run.math.as_ref().map(|m| m.resource_id)),
            ),
            SemanticContent::Table(table) => output.extend(
                table
                    .rows
                    .iter()
                    .flat_map(|row| &row.cells)
                    .flat_map(|cell| &cell.content.runs)
                    .filter_map(|run| run.math.as_ref().map(|m| m.resource_id)),
            ),
            SemanticContent::Image(image) => {
                output.insert(image.resource_id);
            }
            SemanticContent::Svg(svg) => {
                output.insert(svg.resource_id);
            }
            SemanticContent::Children(children) => collect_resource_ids(children, output),
            SemanticContent::List(list) => {
                for item in &list.items {
                    collect_resource_ids(&item.blocks, output);
                    for children in &item.children {
                        collect_list_resource_ids(children, output);
                    }
                }
            }
            SemanticContent::Chart(_) | SemanticContent::Code(_) => {}
        }
    }
}

fn collect_list_resource_ids(list: &wasmppt_deck::ListContent, output: &mut BTreeSet<StableId>) {
    for item in &list.items {
        collect_resource_ids(&item.blocks, output);
        for children in &item.children {
            collect_list_resource_ids(children, output);
        }
    }
}

fn collect_node_ids(nodes: &[SemanticNode], output: &mut BTreeSet<StableId>) {
    for node in nodes {
        output.insert(node.id);
        match &node.content {
            SemanticContent::Children(children) => collect_node_ids(children, output),
            SemanticContent::List(list) => collect_list_node_ids(list, output),
            _ => {}
        }
    }
}

fn collect_list_node_ids(list: &wasmppt_deck::ListContent, output: &mut BTreeSet<StableId>) {
    for item in &list.items {
        output.insert(item.id);
        collect_node_ids(&item.blocks, output);
        for children in &item.children {
            collect_list_node_ids(children, output);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Pattern {
    Stack,
    FlowColumns2,
    FlowColumns3,
    WeightedStart,
    WeightedEnd,
    MediaStart,
    MediaEnd,
    PeerGrid2,
    PeerGrid4,
    PeerGrid6,
    LeadSupporting,
    RelatedCards,
    Gallery2,
    Gallery4,
    Gallery6,
    TableWide,
    Comparison,
}

impl Pattern {
    const MAX_CODE_FLOW_PER_SLOT: usize = 12;
    const ALL: [Self; 17] = [
        Self::Stack,
        Self::FlowColumns2,
        Self::FlowColumns3,
        Self::WeightedStart,
        Self::WeightedEnd,
        Self::MediaStart,
        Self::MediaEnd,
        Self::PeerGrid2,
        Self::PeerGrid4,
        Self::PeerGrid6,
        Self::LeadSupporting,
        Self::RelatedCards,
        Self::Gallery2,
        Self::Gallery4,
        Self::Gallery6,
        Self::TableWide,
        Self::Comparison,
    ];

    fn accepts_first(self, group: &FlowGroup<'_>) -> bool {
        match self {
            Self::Gallery2 | Self::Gallery4 | Self::Gallery6 => group.is_media(),
            _ => true,
        }
    }

    fn prefix_closed(self, prefix: &[FlowGroup<'_>], remaining: &[FlowGroup<'_>]) -> bool {
        match self {
            Self::Stack => {
                // Adding an atomic block can relax the all-breakable stack load limit;
                // adding a non-peer can relax a peer-only topology requirement.
                !(prefix.iter().all(FlowGroup::is_breakable_flow)
                    && remaining.iter().any(|group| !group.is_breakable_flow())
                    || peer_collection(prefix) && remaining.iter().any(|group| !group.is_peer()))
            }
            Self::FlowColumns2 | Self::FlowColumns3 => false,
            // A leading explanation or section can precede the first table.
            Self::TableWide => prefix.iter().any(FlowGroup::has_table),
            _ => false,
        }
    }

    fn frame_variants(self, frame: EmuRect, gap: Emu, groups: usize) -> Vec<Vec<EmuRect>> {
        match self {
            Self::MediaStart => vec![
                columns(frame, gap, &[2, 3]),
                columns(frame, gap, &[1, 1]),
                columns(frame, gap, &[3, 2]),
                rows(frame, gap, &[3, 2]),
            ],
            Self::MediaEnd => vec![
                columns(frame, gap, &[3, 2]),
                columns(frame, gap, &[1, 1]),
                columns(frame, gap, &[2, 3]),
                rows(frame, gap, &[2, 3]),
            ],
            Self::Gallery2 | Self::Gallery4 | Self::Gallery6 => {
                gallery_frame_variants(frame, gap, groups)
            }
            _ => vec![match self {
                Self::Stack | Self::TableWide => vec![frame],
                Self::FlowColumns2 | Self::PeerGrid2 | Self::Comparison => {
                    columns(frame, gap, &[1, 1])
                }
                Self::FlowColumns3 => columns(frame, gap, &[1, 1, 1]),
                Self::WeightedStart => columns(frame, gap, &[3, 2]),
                Self::WeightedEnd => columns(frame, gap, &[2, 3]),
                Self::PeerGrid4 => grid(frame, gap, 2, 2),
                Self::PeerGrid6 => grid(frame, gap, 2, 3),
                Self::LeadSupporting => lead_supporting(frame, gap),
                Self::RelatedCards => Vec::new(),
                Self::MediaStart
                | Self::MediaEnd
                | Self::Gallery2
                | Self::Gallery4
                | Self::Gallery6 => unreachable!(),
            }],
        }
    }

    fn topology(self, slot_count: usize) -> TopologyChoice {
        let kind = match self {
            Self::Stack => LayoutTopology::Stack,
            Self::FlowColumns2 | Self::FlowColumns3 => LayoutTopology::FlowColumns,
            Self::WeightedStart | Self::WeightedEnd => LayoutTopology::WeightedSplit,
            Self::MediaStart => LayoutTopology::MediaStart,
            Self::MediaEnd => LayoutTopology::MediaEnd,
            Self::PeerGrid2 | Self::PeerGrid4 | Self::PeerGrid6 => LayoutTopology::PeerGrid,
            Self::LeadSupporting => LayoutTopology::LeadSupporting,
            Self::RelatedCards if slot_count == 1 => LayoutTopology::Stack,
            Self::RelatedCards => LayoutTopology::PeerGrid,
            Self::Gallery2 | Self::Gallery4 | Self::Gallery6 => LayoutTopology::Gallery,
            Self::TableWide => LayoutTopology::TableWide,
            Self::Comparison => LayoutTopology::Comparison,
        };
        TopologyChoice {
            kind,
            slot_count: u16::try_from(slot_count).unwrap_or(u16::MAX),
        }
    }

    const fn complexity(self) -> u64 {
        match self {
            Self::Stack => 0,
            Self::FlowColumns2 => 10,
            Self::FlowColumns3 => 15,
            Self::WeightedStart | Self::WeightedEnd => 20,
            Self::MediaStart | Self::MediaEnd => 25,
            Self::TableWide => 25,
            Self::Comparison => 30,
            Self::LeadSupporting => 35,
            Self::RelatedCards => 38,
            Self::PeerGrid2 => 40,
            Self::PeerGrid4 => 45,
            Self::PeerGrid6 => 50,
            Self::Gallery2 => 55,
            Self::Gallery4 => 60,
            Self::Gallery6 => 65,
        }
    }

    const fn tie_break(self) -> u64 {
        match self {
            Self::Stack => 0,
            Self::FlowColumns2 => 1,
            Self::FlowColumns3 => 2,
            Self::WeightedStart => 3,
            Self::WeightedEnd => 4,
            Self::MediaStart => 5,
            Self::MediaEnd => 6,
            Self::PeerGrid2 => 7,
            Self::PeerGrid4 => 8,
            Self::PeerGrid6 => 9,
            Self::LeadSupporting => 10,
            Self::RelatedCards => 11,
            Self::Gallery2 => 12,
            Self::Gallery4 => 13,
            Self::Gallery6 => 14,
            Self::TableWide => 15,
            Self::Comparison => 16,
        }
    }

    fn assignments(
        self,
        groups: &[FlowGroup<'_>],
        slots: usize,
        cuts: Option<&BTreeSet<usize>>,
    ) -> Vec<Vec<usize>> {
        if self != Self::TableWide && groups.iter().any(FlowGroup::has_table) {
            return Vec::new();
        }
        match self {
            Self::Stack => {
                if semantic_slots_required(groups) {
                    Vec::new()
                } else {
                    vec![vec![0; groups.len()]]
                }
            }
            Self::FlowColumns2 => {
                if groups.iter().any(FlowGroup::is_media) || peer_collection(groups) {
                    Vec::new()
                } else {
                    bounded_flow_assignments(groups, slots, usize::MAX, cuts)
                }
            }
            Self::FlowColumns3 => {
                if groups.iter().all(FlowGroup::is_code) {
                    bounded_flow_assignments(groups, slots, Self::MAX_CODE_FLOW_PER_SLOT, cuts)
                } else {
                    Vec::new()
                }
            }
            Self::WeightedStart | Self::WeightedEnd => {
                if have_distinct_nodes(groups, 2)
                    && have_distinct_roles(groups)
                    && !mixed_media(groups)
                    && !groups.iter().all(FlowGroup::is_media)
                {
                    contiguous_assignments_at_cuts(groups.len(), slots, cuts)
                } else {
                    Vec::new()
                }
            }
            Self::MediaStart | Self::MediaEnd => media_assignment(groups, self),
            Self::PeerGrid2 => {
                if groups.len() == 2 && groups.iter().all(FlowGroup::is_peer) {
                    unique_assignment(groups.len(), slots)
                } else {
                    Vec::new()
                }
            }
            Self::PeerGrid4 => {
                if (3..=4).contains(&groups.len()) && groups.iter().all(FlowGroup::is_peer) {
                    unique_assignment(groups.len(), slots)
                } else {
                    Vec::new()
                }
            }
            Self::PeerGrid6 => {
                if (5..=6).contains(&groups.len()) && groups.iter().all(FlowGroup::is_peer) {
                    unique_assignment(groups.len(), slots)
                } else {
                    Vec::new()
                }
            }
            Self::LeadSupporting => {
                if groups.len() == 3
                    && groups.iter().all(FlowGroup::is_peer)
                    && !groups.iter().any(FlowGroup::is_media)
                {
                    unique_assignment(groups.len(), slots)
                } else {
                    Vec::new()
                }
            }
            Self::RelatedCards => {
                if (1..=3).contains(&groups.len()) && groups.iter().all(FlowGroup::is_related_card)
                {
                    unique_assignment(groups.len(), slots)
                } else {
                    Vec::new()
                }
            }
            Self::Gallery2 => {
                if groups.len() == 2 && gallery_collection(groups) {
                    unique_assignment(groups.len(), slots)
                } else {
                    Vec::new()
                }
            }
            Self::Gallery4 => {
                if (3..=4).contains(&groups.len()) && gallery_collection(groups) {
                    unique_assignment(groups.len(), slots)
                } else {
                    Vec::new()
                }
            }
            Self::Gallery6 => {
                if (5..=6).contains(&groups.len()) && gallery_collection(groups) {
                    unique_assignment(groups.len(), slots)
                } else {
                    Vec::new()
                }
            }
            Self::TableWide => {
                if groups.iter().any(FlowGroup::has_table) {
                    vec![vec![0; groups.len()]]
                } else {
                    Vec::new()
                }
            }
            Self::Comparison => {
                if groups.len() == 2 && groups.iter().all(FlowGroup::is_peer) {
                    vec![vec![0, 1]]
                } else {
                    Vec::new()
                }
            }
        }
    }

    fn accepts_group(self, group: &FlowGroup<'_>, slot: usize) -> bool {
        match self {
            Self::MediaStart => group.is_media() == (slot == 0),
            Self::MediaEnd => group.is_media() == (slot == 1),
            Self::Gallery2 | Self::Gallery4 | Self::Gallery6 => group.is_media(),
            Self::Comparison => group.is_peer(),
            _ => true,
        }
    }
}

fn grid(frame: EmuRect, gap: Emu, columns_count: usize, rows_count: usize) -> Vec<EmuRect> {
    rows(frame, gap, &vec![1; rows_count])
        .into_iter()
        .flat_map(|row| columns(row, gap, &vec![1; columns_count]))
        .collect()
}

fn lead_supporting(frame: EmuRect, gap: Emu) -> Vec<EmuRect> {
    let row_frames = rows(frame, gap, &[3, 2]);
    let mut frames = vec![row_frames[0]];
    frames.extend(columns(row_frames[1], gap, &[1, 1]));
    frames
}

fn gallery_frame_variants(frame: EmuRect, gap: Emu, groups: usize) -> Vec<Vec<EmuRect>> {
    match groups {
        0 => Vec::new(),
        1 => vec![vec![frame]],
        2 => vec![columns(frame, gap, &[1, 1]), rows(frame, gap, &[1, 1])],
        3 => vec![
            columns(frame, gap, &[1, 1, 1]),
            rows(frame, gap, &[1, 1, 1]),
            grid(frame, gap, 2, 2).into_iter().take(3).collect(),
        ],
        4 => vec![grid(frame, gap, 2, 2)],
        5 | 6 => vec![
            grid(frame, gap, 3, 2).into_iter().take(groups).collect(),
            grid(frame, gap, 2, 3).into_iter().take(groups).collect(),
        ],
        _ => Vec::new(),
    }
}

fn related_media_text_groups<'a>(
    groups: &[FlowGroup<'a>],
    relations: &[MediaTextRelation],
) -> Option<Vec<FlowGroup<'a>>> {
    if !matches!(groups.len(), 2 | 4 | 6) {
        return None;
    }
    let mut cards = Vec::with_capacity(groups.len() / 2);
    for pair in groups.chunks_exact(2) {
        let [left, right] = pair else {
            return None;
        };
        let related = relations.iter().any(|relation| {
            !relation.explicit_caption
                && ((group_contains(left, relation.media_node_id)
                    && group_contains(right, relation.text_node_id))
                    || (group_contains(right, relation.media_node_id)
                        && group_contains(left, relation.text_node_id)))
        });
        if !related || left.is_media() == right.is_media() {
            return None;
        }
        cards.push(FlowGroup {
            units: pair
                .iter()
                .flat_map(|group| group.units.iter().cloned())
                .collect(),
        });
    }
    Some(cards)
}

fn group_contains(group: &FlowGroup<'_>, node_id: StableId) -> bool {
    group.units.iter().any(|unit| unit.node.id == node_id)
}

fn aspect_packed_frame_variants(
    frame: EmuRect,
    gap: Emu,
    groups: &[FlowGroup<'_>],
    measurer: &Measurer<'_>,
) -> Vec<Vec<EmuRect>> {
    const ASPECT_SCALE: u64 = 10_000;
    const TRACK_SCALE: u64 = 100_000_000;
    const MAX_VARIANTS: usize = 48;

    if groups.is_empty() {
        return Vec::new();
    }
    let aspects = groups
        .iter()
        .map(|group| {
            let size = group
                .units
                .iter()
                .find_map(|unit| measurer.intrinsic_size(unit.node))?;
            let aspect = u64::from(size.width)
                .saturating_mul(ASPECT_SCALE)
                .checked_div(u64::from(size.height).max(1))?
                .clamp(1, i64::MAX as u64);
            Some(i64::try_from(aspect).unwrap_or(i64::MAX).max(1))
        })
        .collect::<Option<Vec<_>>>();
    let Some(aspects) = aspects else {
        return gallery_frame_variants(frame, gap, groups.len());
    };
    // Identical-aspect peers have no author-supplied priority. Unequal row partitions
    // would recreate a hero slot merely to consume whitespace, even with equal captions.
    if aspects.iter().all(|aspect| *aspect == aspects[0]) {
        return gallery_frame_variants(frame, gap, groups.len());
    }

    // Equal tracks remain candidates: a partial final row must not steal height from
    // its peers and make five readable cards unavailable while six fit.
    let mut variants = gallery_frame_variants(frame, gap, groups.len());
    let floor_widths = aspects
        .iter()
        .map(|aspect| (*aspect).max(ASPECT_SCALE as i64))
        .collect::<Vec<_>>();
    let floor_heights = aspects
        .iter()
        .map(|aspect| (ASPECT_SCALE as i64).saturating_mul(ASPECT_SCALE as i64) / (*aspect).max(1))
        .map(|aspect| aspect.max(ASPECT_SCALE as i64))
        .collect::<Vec<_>>();
    variants.push(columns(frame, gap, &floor_widths));
    variants.push(rows(frame, gap, &floor_heights));
    for tracks in 1..=groups.len().min(3) {
        for assignment in contiguous_assignments(groups.len(), tracks) {
            let ranges = assignment_ranges(&assignment, tracks);
            let row_weights = ranges
                .iter()
                .map(|range| {
                    let sum = aspects[range.clone()].iter().copied().sum::<i64>().max(1);
                    i64::try_from(TRACK_SCALE / u64::try_from(sum).unwrap_or(u64::MAX).max(1))
                        .unwrap_or(1)
                        .max(1)
                })
                .collect::<Vec<_>>();
            let row_frames = rows(frame, gap, &row_weights);
            let mut packed_rows = Vec::with_capacity(groups.len());
            for (row, range) in row_frames.into_iter().zip(&ranges) {
                packed_rows.extend(columns(row, gap, &aspects[range.clone()]));
            }
            variants.push(packed_rows);

            let column_weights = ranges
                .iter()
                .map(|range| {
                    let inverse_sum = aspects[range.clone()]
                        .iter()
                        .map(|aspect| {
                            i64::try_from(TRACK_SCALE / u64::try_from(*aspect).unwrap_or(1).max(1))
                                .unwrap_or(i64::MAX)
                        })
                        .sum::<i64>()
                        .max(1);
                    i64::try_from(TRACK_SCALE / u64::try_from(inverse_sum).unwrap_or(u64::MAX))
                        .unwrap_or(1)
                        .max(1)
                })
                .collect::<Vec<_>>();
            let column_frames = columns(frame, gap, &column_weights);
            let mut packed_columns = Vec::with_capacity(groups.len());
            for (column, range) in column_frames.into_iter().zip(&ranges) {
                let inverse = aspects[range.clone()]
                    .iter()
                    .map(|aspect| {
                        i64::try_from(TRACK_SCALE / u64::try_from(*aspect).unwrap_or(1).max(1))
                            .unwrap_or(i64::MAX)
                            .max(1)
                    })
                    .collect::<Vec<_>>();
                packed_columns.extend(rows(column, gap, &inverse));
            }
            variants.push(packed_columns);
        }
    }
    variants.sort_by_key(|frames| {
        frames
            .iter()
            .map(|frame| (frame.x, frame.y, frame.width, frame.height))
            .collect::<Vec<_>>()
    });
    variants.dedup();
    variants.truncate(MAX_VARIANTS);
    variants
}

fn ends_in_hard_break(unit: &FlowUnit<'_>) -> bool {
    let (SemanticContent::Text(text), FragmentSlice::Text { end, .. }) =
        (&unit.node.content, unit.slice)
    else {
        return false;
    };
    let mut offset = 0usize;
    for run in &text.runs {
        let run_end = offset + run.layout_text().len();
        if end as usize > offset && end as usize <= run_end {
            return run.layout_text()[..end as usize - offset]
                .chars()
                .next_back()
                .is_some_and(|character| {
                    matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}')
                });
        }
        offset = run_end;
    }
    false
}

fn continuous_cut_frontier(
    groups: &[FlowGroup<'_>],
    frames: &[EmuRect],
    region: &TemplateRegion,
    measurer: &mut Measurer<'_>,
) -> BTreeSet<usize> {
    let mut cuts = BTreeSet::new();
    let width = frames
        .iter()
        .map(|frame| frame.width)
        .min()
        .unwrap_or(1)
        .saturating_sub(region.margins.left)
        .saturating_sub(region.margins.right)
        .max(1);
    let size = region
        .text_levels
        .first()
        .and_then(|level| level.font_size)
        .unwrap_or(2_000);
    let mut start = 0;
    while start < groups.len() {
        let mut end = start + 1;
        while end < groups.len() && continues_text(&groups[end - 1], &groups[end]) {
            end += 1;
        }
        if end > start + 1 {
            let mut positions = Vec::with_capacity(end - start);
            let mut advance = 0i64;
            let mut line = 0;
            for (offset, group) in groups[start..end].iter().enumerate() {
                let unit = group.units.last().expect("flow groups are nonempty");
                advance = advance.saturating_add(
                    measurer.inline_text_width(unit.node, unit.slice, region, size),
                );
                let cut = start + offset + 1;
                if cut < end {
                    positions.push((cut, advance));
                    if ends_in_hard_break(unit) {
                        cuts.insert(cut);
                    }
                    if advance / width > line {
                        cuts.insert(cut);
                        line = advance / width;
                    }
                }
            }
            // Include demand-balanced cuts before enumeration is bounded. Sentence count is
            // not geometric demand; a long first sentence should not bias the sampled frontier.
            for slot in 1..frames.len() {
                let target = advance.saturating_mul(slot as i64) / frames.len().max(1) as i64;
                if let Some((cut, _)) = positions
                    .iter()
                    .min_by_key(|(cut, value)| (value.abs_diff(target), std::cmp::Reverse(*cut)))
                {
                    cuts.insert(*cut);
                }
            }
            cuts.insert(start + 1);
            cuts.insert(end - 1);
        }
        if end < groups.len() {
            cuts.insert(end);
        }
        start = end;
    }
    cuts
}

fn assignment_ranges(assignment: &[usize], slots: usize) -> Vec<std::ops::Range<usize>> {
    (0..slots)
        .filter_map(|slot| {
            let start = assignment.iter().position(|assigned| *assigned == slot)?;
            let end = assignment
                .iter()
                .rposition(|assigned| *assigned == slot)?
                .saturating_add(1);
            Some(start..end)
        })
        .collect()
}

fn unique_assignment(groups: usize, slots: usize) -> Vec<Vec<usize>> {
    if groups <= slots {
        vec![(0..groups).collect()]
    } else {
        Vec::new()
    }
}

fn contiguous_assignments(groups: usize, slots: usize) -> Vec<Vec<usize>> {
    contiguous_assignments_at_cuts(groups, slots, None)
}

fn contiguous_assignments_at_cuts(
    groups: usize,
    slots: usize,
    allowed: Option<&BTreeSet<usize>>,
) -> Vec<Vec<usize>> {
    if groups == 0 || slots == 0 {
        return Vec::new();
    }
    let used_slots = slots.min(groups);
    let mut output = Vec::new();
    let mut cuts = Vec::with_capacity(used_slots.saturating_sub(1));
    enumerate_cuts(groups, used_slots, 1, allowed, &mut cuts, &mut output);
    output
}

fn bounded_flow_assignments(
    groups: &[FlowGroup<'_>],
    slots: usize,
    maximum_per_slot: usize,
    allowed: Option<&BTreeSet<usize>>,
) -> Vec<Vec<usize>> {
    // Prefix counts make checking a cut constant-time, even for long continuous prose.
    let mut prefix = vec![0usize];
    let mut continuation = vec![false; groups.len()];
    for (index, group) in groups.iter().enumerate() {
        continuation[index] = index > 0 && continues_text(&groups[index - 1], group);
        prefix.push(
            prefix[index] + flow_load(std::slice::from_ref(group))
                - usize::from(continuation[index]),
        );
    }
    bounded_partitions(
        groups.len(),
        slots,
        maximum_per_slot,
        allowed,
        |start, end| prefix[end] - prefix[start] + usize::from(continuation[start]),
    )
}

#[cfg(test)]
fn bounded_contiguous_assignments(
    groups: usize,
    slots: usize,
    maximum_per_slot: usize,
) -> Vec<Vec<usize>> {
    bounded_partitions(groups, slots, maximum_per_slot, None, |start, end| {
        end - start
    })
}

fn bounded_partitions(
    groups: usize,
    slots: usize,
    maximum: usize,
    allowed: Option<&BTreeSet<usize>>,
    load: impl Fn(usize, usize) -> usize,
) -> Vec<Vec<usize>> {
    fn visit(
        groups: usize,
        slots: usize,
        maximum: usize,
        load: &impl Fn(usize, usize) -> usize,
        allowed: Option<&BTreeSet<usize>>,
        cuts: &mut Vec<usize>,
        output: &mut Vec<Vec<usize>>,
    ) {
        const MAX_PARTITIONS: usize = 256;
        if output.len() == MAX_PARTITIONS {
            return;
        }
        let start = cuts.last().copied().unwrap_or(0);
        let remaining = slots - cuts.len();
        if load(start, groups) > maximum.saturating_mul(remaining) {
            return;
        }
        if remaining == 1 {
            let mut previous = 0;
            let mut assignment = Vec::with_capacity(groups);
            for (slot, end) in cuts.iter().copied().chain([groups]).enumerate() {
                assignment.extend(std::iter::repeat_n(slot, end - previous));
                previous = end;
            }
            output.push(assignment);
            return;
        }
        let mut ends = (start + 1..=groups - (remaining - 1))
            .filter(|end| allowed.is_none_or(|allowed| allowed.contains(end)))
            .collect::<Vec<_>>();
        let balanced = start + (groups - start).div_ceil(remaining);
        ends.sort_by_key(|end| (end.abs_diff(balanced), std::cmp::Reverse(*end)));
        for end in ends {
            if load(start, end) > maximum {
                continue;
            }
            if load(end, groups) > maximum.saturating_mul(remaining - 1) {
                continue;
            }
            cuts.push(end);
            visit(groups, slots, maximum, load, allowed, cuts, output);
            cuts.pop();
            if output.len() == MAX_PARTITIONS {
                break;
            }
        }
    }
    if groups == 0 || slots == 0 {
        return Vec::new();
    }
    let mut output = Vec::new();
    visit(
        groups,
        slots.min(groups),
        maximum,
        &load,
        allowed,
        &mut Vec::new(),
        &mut output,
    );
    output
}

fn continues_text(left: &FlowGroup<'_>, right: &FlowGroup<'_>) -> bool {
    match (left.units.last(), right.units.first()) {
        (Some(left), Some(right)) => {
            left.node.id == right.node.id
                && matches!((left.slice, right.slice),
                (FragmentSlice::Text { end, .. }, FragmentSlice::Text { start, .. }) if end == start)
        }
        _ => false,
    }
}

fn flow_load(groups: &[FlowGroup<'_>]) -> usize {
    let mut total = 0usize;
    let mut previous: Option<&FlowUnit<'_>> = None;
    for unit in groups.iter().flat_map(|group| &group.units) {
        total += match unit.slice {
            FragmentSlice::Text { start, .. }
                if previous.is_some_and(|left| {
                    left.node.id == unit.node.id
                        && matches!(left.slice, FragmentSlice::Text { end, .. } if end == start)
                }) =>
            {
                0
            }
            FragmentSlice::ListItems { start, end }
            | FragmentSlice::CodeLines { start, end }
            | FragmentSlice::TableRows { start, end } => (end - start) as usize,
            _ => 1,
        };
        previous = Some(unit);
    }
    total
}

fn rendering_runs<'a>(
    groups: &[FlowGroup<'a>],
    assignment: &[usize],
) -> Vec<(FlowGroup<'a>, usize)> {
    let mut output = Vec::<(FlowGroup<'a>, usize)>::new();
    for (group, slot) in groups.iter().zip(assignment.iter().copied()) {
        let merge =
            output.last().is_some_and(|(previous, previous_slot)| {
                *previous_slot == slot
                    && previous.units.last().zip(group.units.first()).is_some_and(
                        |(left, right)| {
                            left.node.id == right.node.id
                                && contiguous_slice(left.slice, right.slice).is_some()
                        },
                    )
            });
        if !merge {
            output.push((FlowGroup { units: Vec::new() }, slot));
        }
        let rendering = &mut output.last_mut().expect("a rendering group exists").0;
        for unit in &group.units {
            if let Some(previous) = rendering.units.last_mut() {
                if previous.node.id == unit.node.id {
                    if let Some(slice) = contiguous_slice(previous.slice, unit.slice) {
                        previous.slice = slice;
                        continue;
                    }
                }
            }
            rendering.units.push(unit.clone());
        }
    }
    output
}

fn enumerate_cuts(
    groups: usize,
    slots: usize,
    next: usize,
    allowed: Option<&BTreeSet<usize>>,
    cuts: &mut Vec<usize>,
    output: &mut Vec<Vec<usize>>,
) {
    const MAX_PARTITIONS: usize = 256;
    if output.len() == MAX_PARTITIONS {
        return;
    }
    if cuts.len() + 1 == slots {
        let mut assignment = Vec::with_capacity(groups);
        let mut previous = 0usize;
        for (slot, end) in cuts.iter().copied().chain([groups]).enumerate() {
            assignment.extend(std::iter::repeat_n(slot, end.saturating_sub(previous)));
            previous = end;
        }
        output.push(assignment);
        return;
    }
    let remaining_cuts = slots.saturating_sub(cuts.len() + 1);
    let last = groups.saturating_sub(remaining_cuts);
    let start = cuts.last().copied().unwrap_or(0);
    let balanced = start + (groups - start).div_ceil(slots - cuts.len());
    let mut candidates = (next..=last)
        .filter(|cut| allowed.is_none_or(|allowed| allowed.contains(cut)))
        .collect::<Vec<_>>();
    candidates.sort_by_key(|cut| (cut.abs_diff(balanced), std::cmp::Reverse(*cut)));
    for cut in candidates {
        cuts.push(cut);
        enumerate_cuts(groups, slots, cut + 1, allowed, cuts, output);
        cuts.pop();
        if output.len() == MAX_PARTITIONS {
            break;
        }
    }
}

fn media_assignment(groups: &[FlowGroup<'_>], pattern: Pattern) -> Vec<Vec<usize>> {
    let media = groups.iter().filter(|group| group.is_media()).count();
    if media == 0 || media == groups.len() {
        return Vec::new();
    }
    let media_slot = usize::from(pattern == Pattern::MediaEnd);
    vec![
        groups
            .iter()
            .map(|group| {
                if group.is_media() {
                    media_slot
                } else {
                    1 - media_slot
                }
            })
            .collect(),
    ]
}

fn have_distinct_nodes(groups: &[FlowGroup<'_>], minimum: usize) -> bool {
    groups
        .iter()
        .filter_map(|group| group.units.first().map(|unit| unit.node.id))
        .collect::<BTreeSet<_>>()
        .len()
        >= minimum
}

fn have_distinct_roles(groups: &[FlowGroup<'_>]) -> bool {
    let mut roles = groups
        .iter()
        .flat_map(|group| &group.units)
        .map(|unit| unit.node.role);
    roles
        .next()
        .is_some_and(|first| roles.any(|role| role != first))
}

fn mixed_media(groups: &[FlowGroup<'_>]) -> bool {
    groups.iter().any(FlowGroup::is_media) && !groups.iter().all(FlowGroup::is_media)
}

fn peer_collection(groups: &[FlowGroup<'_>]) -> bool {
    groups.len() >= 2 && groups.iter().all(FlowGroup::is_peer)
}

fn gallery_collection(groups: &[FlowGroup<'_>]) -> bool {
    groups.iter().all(FlowGroup::is_media) && groups.iter().any(FlowGroup::is_gallery_item)
}

fn semantic_slots_required(groups: &[FlowGroup<'_>]) -> bool {
    peer_collection(groups)
        || mixed_media(groups)
        || (groups.len() >= 2 && groups.iter().all(FlowGroup::is_media))
        || groups.iter().all(FlowGroup::has_table)
}

fn columns(frame: EmuRect, gap: Emu, weights: &[i64]) -> Vec<EmuRect> {
    divide(frame, gap, weights, true)
}

fn rows(frame: EmuRect, gap: Emu, weights: &[i64]) -> Vec<EmuRect> {
    divide(frame, gap, weights, false)
}

fn divide(frame: EmuRect, gap: Emu, weights: &[i64], horizontal: bool) -> Vec<EmuRect> {
    let gaps = gap.saturating_mul(weights.len().saturating_sub(1) as i64);
    let available = if horizontal {
        frame.width
    } else {
        frame.height
    }
    .saturating_sub(gaps);
    let total = weights.iter().sum::<i64>().max(1);
    let mut cursor = if horizontal { frame.x } else { frame.y };
    weights
        .iter()
        .enumerate()
        .map(|(index, weight)| {
            let extent = if index + 1 == weights.len() {
                let end = if horizontal {
                    frame.x.saturating_add(frame.width)
                } else {
                    frame.y.saturating_add(frame.height)
                };
                end.saturating_sub(cursor)
            } else {
                available.saturating_mul(*weight) / total
            };
            let output = if horizontal {
                EmuRect {
                    x: cursor,
                    y: frame.y,
                    width: extent,
                    height: frame.height,
                }
            } else {
                EmuRect {
                    x: frame.x,
                    y: cursor,
                    width: frame.width,
                    height: extent,
                }
            };
            cursor = cursor.saturating_add(extent).saturating_add(gap);
            output
        })
        .collect()
}

#[derive(Clone)]
struct FlowGroup<'a> {
    units: Vec<FlowUnit<'a>>,
}

struct SlideAttempt<'a> {
    font_size: u32,
    title_reservation: Emu,
    candidates: &'a mut usize,
}

#[derive(Clone, Copy)]
struct PaginationRequest<'groups, 'nodes> {
    groups: &'groups [FlowGroup<'nodes>],
    region: &'groups TemplateRegion,
    slide_id: StableId,
    relations: &'groups [MediaTextRelation],
    first_page_nodes: &'groups [StableId],
    allow_weak_separation: bool,
}

struct AssignmentRequest<'request, 'nodes> {
    pattern: Pattern,
    groups: &'request [FlowGroup<'nodes>],
    region: &'request TemplateRegion,
    frames: &'request [EmuRect],
    assignment: &'request [usize],
    relations: &'request [MediaTextRelation],
}

#[derive(Clone, Copy)]
struct MediaTextDemand {
    media_size: PixelSize,
    text_min_width: Emu,
    text_preferred_width: Emu,
    text_height: Emu,
}

fn media_text_demand(
    groups: &[FlowGroup<'_>],
    region: &TemplateRegion,
    measurer: &mut Measurer<'_>,
) -> Result<Option<MediaTextDemand>, PlanError> {
    let mut media_size = None;
    let mut media_count = 0usize;
    let mut text_min_width = 0;
    let mut text_preferred_width = 0;
    let mut text_height: Emu = 0;
    let mut text_count = 0usize;
    for unit in groups.iter().flat_map(|group| &group.units) {
        if let Some(size) = measurer.intrinsic_size(unit.node) {
            media_size = Some(size);
            media_count = media_count.saturating_add(1);
            continue;
        }
        if !matches!(
            unit.node.content,
            SemanticContent::Text(_) | SemanticContent::List(_) | SemanticContent::Code(_)
        ) {
            continue;
        }
        let preferred = region
            .text_levels
            .first()
            .and_then(|level| level.font_size)
            .unwrap_or(2_000);
        let size = measurer.font_size_for_role(unit.node, region, preferred);
        let measured = measurer
            .measure(unit.node, unit.slice, region, region.frame, size, 0)
            .map_err(|failure| measure_error(failure, unit.node.id))?;
        // Demand is measured on the text itself, while composition reserves the paragraph's
        // hanging/list margin as well. Omitting it admits a lane narrower than its longest
        // unbroken word and can place a bullet alone on a browser line.
        let (margin, indent) = if matches!(unit.node.content, SemanticContent::List(_)) {
            wasmppt_deck::list_paragraph_indentation(region, 0, true)
        } else {
            wasmppt_deck::paragraph_indentation(region.text_levels.first(), 0, false)
        };
        let paragraph_inset = margin.max(margin.saturating_add(indent)).max(0);
        text_min_width = text_min_width.max(measured.width.min.saturating_add(paragraph_inset));
        text_preferred_width =
            text_preferred_width.max(measured.width.preferred.saturating_add(paragraph_inset));
        text_height = text_height.saturating_add(measured.height);
        text_count = text_count.saturating_add(1);
    }
    if media_count != 1 || text_count == 0 {
        return Ok(None);
    }
    Ok(media_size.map(|media_size| MediaTextDemand {
        media_size,
        text_min_width,
        text_preferred_width,
        text_height,
    }))
}

fn media_text_frame_variants(
    pattern: Pattern,
    region: &TemplateRegion,
    gap: Emu,
    column_gap: Emu,
    media_floor: Emu,
    demand: MediaTextDemand,
) -> Vec<Vec<EmuRect>> {
    let frame = region.frame;
    let margins = region.margins;
    let style = region.generation_style;
    let horizontal_margins = margins.left.saturating_add(margins.right);
    let vertical_margins = margins.top.saturating_add(margins.bottom);
    let available_width = frame.width.saturating_sub(column_gap).max(1);
    let available_height = frame.height.saturating_sub(gap).max(1);
    let usable_height = frame
        .height
        .saturating_sub(vertical_margins)
        .max(media_floor);
    let ideal_media_width = usable_height
        .saturating_mul(i64::from(demand.media_size.width))
        .checked_div(i64::from(demand.media_size.height).max(1))
        .unwrap_or(available_width)
        .saturating_add(horizontal_margins);
    let media_min_width = media_floor.saturating_add(horizontal_margins);
    let reserved_text_width = frame
        .width
        .saturating_mul(i64::from(style.min_text_width_percent.unwrap_or(0)))
        .saturating_add(99)
        / 100;
    let text_min_width = demand
        .text_min_width
        .saturating_add(horizontal_margins)
        .max(reserved_text_width);
    let text_preferred_width = demand
        .text_preferred_width
        .saturating_add(horizontal_margins);
    let mut media_widths = BTreeSet::new();
    media_widths.extend([
        media_min_width,
        ideal_media_width,
        available_width / 2,
        available_width.saturating_sub(text_preferred_width),
        available_width.saturating_sub(text_min_width),
    ]);

    let mut variants = Vec::new();
    for media_width in media_widths {
        if media_width < media_min_width
            || (style.media_alignment.is_some() && media_width > ideal_media_width)
            || available_width.saturating_sub(media_width) < text_min_width
        {
            continue;
        }
        let first_width = if pattern == Pattern::MediaStart {
            media_width
        } else {
            available_width.saturating_sub(media_width)
        };
        variants.push(split_pair(frame, column_gap, first_width, true));
    }

    let usable_width = frame
        .width
        .saturating_sub(horizontal_margins)
        .max(media_floor);
    let ideal_media_height = usable_width
        .saturating_mul(i64::from(demand.media_size.height))
        .checked_div(i64::from(demand.media_size.width).max(1))
        .unwrap_or(available_height)
        .saturating_add(vertical_margins);
    let media_min_height = media_floor.saturating_add(vertical_margins);
    let text_min_height = demand
        .text_height
        .min(available_height / 2)
        .max(vertical_margins.saturating_add(1));
    let mut media_heights = BTreeSet::new();
    media_heights.extend([
        media_min_height,
        ideal_media_height,
        available_height / 2,
        available_height.saturating_sub(demand.text_height),
    ]);
    for media_height in media_heights {
        if media_height < media_min_height
            || available_height.saturating_sub(media_height) < text_min_height
        {
            continue;
        }
        let first_height = if pattern == Pattern::MediaStart {
            media_height
        } else {
            available_height.saturating_sub(media_height)
        };
        variants.push(split_pair(frame, gap, first_height, false));
    }
    variants.sort_by_key(|frames| {
        frames
            .iter()
            .map(|frame| (frame.x, frame.y, frame.width, frame.height))
            .collect::<Vec<_>>()
    });
    variants.dedup();
    variants
}

fn split_pair(frame: EmuRect, gap: Emu, first_extent: Emu, horizontal: bool) -> Vec<EmuRect> {
    let available = if horizontal {
        frame.width
    } else {
        frame.height
    }
    .saturating_sub(gap)
    .max(1);
    let first_extent = first_extent.clamp(1, available.saturating_sub(1).max(1));
    let second_extent = available.saturating_sub(first_extent).max(1);
    if horizontal {
        vec![
            EmuRect {
                width: first_extent,
                ..frame
            },
            EmuRect {
                x: frame.x.saturating_add(first_extent).saturating_add(gap),
                width: second_extent,
                ..frame
            },
        ]
    } else {
        vec![
            EmuRect {
                height: first_extent,
                ..frame
            },
            EmuRect {
                y: frame.y.saturating_add(first_extent).saturating_add(gap),
                height: second_extent,
                ..frame
            },
        ]
    }
}

struct FitTarget<'a> {
    pattern: Pattern,
    region: &'a TemplateRegion,
    frames: &'a [EmuRect],
    lane: usize,
    y: Emu,
    relations: &'a [MediaTextRelation],
    tables_on_page: &'a BTreeSet<StableId>,
    center_single_statement: bool,
}

impl FlowGroup<'_> {
    fn is_media(&self) -> bool {
        self.units.first().is_some_and(|unit| {
            matches!(
                unit.node.role,
                SemanticRole::Figure
                    | SemanticRole::Gallery
                    | SemanticRole::Chart
                    | SemanticRole::Diagram
            )
        })
    }

    fn is_media_only(&self) -> bool {
        !self.units.is_empty()
            && self
                .units
                .iter()
                .all(|unit| semantic_node_is_media_only(unit.node))
    }

    fn has_table(&self) -> bool {
        self.units
            .iter()
            .any(|unit| matches!(unit.node.content, SemanticContent::Table(_)))
    }

    fn is_gallery_item(&self) -> bool {
        !self.units.is_empty() && self.units.iter().all(|unit| unit.gallery_item)
    }

    fn is_related_card(&self) -> bool {
        self.units.iter().any(|unit| {
            matches!(
                unit.node.role,
                SemanticRole::Figure | SemanticRole::Chart | SemanticRole::Diagram
            )
        }) && self
            .units
            .iter()
            .any(|unit| matches!(unit.node.content, SemanticContent::Text(_)))
    }

    fn is_peer(&self) -> bool {
        !self.is_gallery_item()
            && self.units.first().is_some_and(|unit| {
                matches!(
                    unit.node.role,
                    SemanticRole::Section
                        | SemanticRole::Statement
                        | SemanticRole::Quote
                        | SemanticRole::Definition
                        | SemanticRole::Figure
                        | SemanticRole::Chart
                        | SemanticRole::Diagram
                )
            })
    }

    fn is_breakable_flow(&self) -> bool {
        self.units.first().is_some_and(|unit| {
            matches!(
                unit.node.role,
                SemanticRole::Prose | SemanticRole::List | SemanticRole::Code
            ) && !matches!(unit.slice, FragmentSlice::Whole)
        })
    }

    fn is_code(&self) -> bool {
        self.units
            .first()
            .is_some_and(|unit| unit.node.role == SemanticRole::Code)
    }
}

fn canonical_text_image_pair(nodes: &[SemanticNode]) -> bool {
    nodes.len() == 2
        && nodes
            .iter()
            .filter(|node| {
                matches!(
                    node.content,
                    SemanticContent::Image(_) | SemanticContent::Svg(_)
                ) && node.role == SemanticRole::Figure
            })
            .count()
            == 1
        && nodes
            .iter()
            .filter(|node| {
                matches!(node.role, SemanticRole::Prose | SemanticRole::List)
                    && matches!(
                        node.content,
                        SemanticContent::Text(_) | SemanticContent::List(_)
                    )
            })
            .count()
            == 1
}

fn semantic_node_is_media_only(node: &SemanticNode) -> bool {
    match node.role {
        SemanticRole::Figure | SemanticRole::Chart | SemanticRole::Diagram => true,
        SemanticRole::Gallery => match &node.content {
            SemanticContent::Children(children) => {
                !children.is_empty() && children.iter().all(semantic_node_is_media_only)
            }
            _ => false,
        },
        _ => false,
    }
}

fn group_units<'a>(units: &[FlowUnit<'a>]) -> Vec<FlowGroup<'a>> {
    let mut groups = Vec::<FlowGroup<'a>>::new();
    for unit in units {
        if let Some(group) = groups.last_mut() {
            if group.units[0].group == unit.group {
                group.units.push(unit.clone());
                continue;
            }
        }
        groups.push(FlowGroup {
            units: vec![unit.clone()],
        });
    }
    groups
}

struct FittedPlacement<'a> {
    node: &'a SemanticNode,
    slice: FragmentSlice,
    frame: EmuRect,
    font_size: u32,
    reduction: u32,
    width_penalty: u64,
    font_risk: bool,
    media: Option<MediaPlacement>,
    repeat_table_header_rows: u32,
}

struct FittedGroup<'a> {
    placements: Vec<FittedPlacement<'a>>,
    bottom: Emu,
}

#[derive(Clone)]
struct CandidatePage {
    end: usize,
    score: CandidateScore,
    topology: TopologyChoice,
    placements: Vec<PlannedRegion>,
}

struct FittedCandidate {
    placements: Vec<PlannedRegion>,
    score: CandidateScore,
    demand: u64,
    slot_count: usize,
    font_risks: Vec<StableId>,
}

#[derive(Clone)]
struct PagePlacement {
    topology: TopologyChoice,
    regions: Vec<PlannedRegion>,
}

impl Default for PagePlacement {
    fn default() -> Self {
        Self {
            topology: TopologyChoice::stack(),
            regions: Vec::new(),
        }
    }
}

struct CandidateScoreInput<'a, 'nodes> {
    pattern: Pattern,
    groups: &'a [FlowGroup<'nodes>],
    frames: &'a [EmuRect],
    cursors: &'a [Emu],
    reductions: &'a [u32],
    width_loss: u64,
    alignment_loss: u64,
    relation_loss: u64,
    font_step: u32,
}

fn candidate_score(input: CandidateScoreInput<'_, '_>) -> CandidateScore {
    let CandidateScoreInput {
        pattern,
        groups,
        frames,
        cursors,
        reductions,
        width_loss,
        alignment_loss,
        relation_loss,
        font_step,
    } = input;
    let used_heights = frames
        .iter()
        .zip(cursors)
        .map(|(frame, cursor)| cursor.saturating_sub(frame.y).min(frame.height).max(0) as u64)
        .collect::<Vec<_>>();
    let max_used = used_heights.iter().copied().max().unwrap_or(0);
    let min_used = used_heights.iter().copied().min().unwrap_or(0);
    let imbalance = max_used.saturating_sub(min_used).saturating_mul(1_000) / max_used.max(1);
    let available = frames
        .iter()
        .map(|frame| frame.height.max(0) as u64)
        .sum::<u64>()
        .max(1);
    let used = used_heights.iter().sum::<u64>().min(available);
    let whitespace_ratio = available.saturating_sub(used).saturating_mul(1_000) / available;
    let whitespace = whitespace_ratio.saturating_mul(whitespace_ratio);
    let _ = groups;
    let reduction = u64::from(reductions.iter().copied().max().unwrap_or(0) / font_step.max(1));
    let typography = reduction.saturating_mul(reduction).saturating_mul(1000);
    let source_order_balance = used_heights.windows(2).fold(0u64, |penalty, pair| {
        penalty.saturating_add(pair[1].saturating_sub(pair[0]))
    });
    CandidateScore {
        typography,
        break_penalty: 0,
        collection_balance: 0,
        alignment_loss,
        crop_loss: width_loss,
        relation_loss,
        imbalance,
        orphaning: 0,
        whitespace,
        complexity: pattern.complexity(),
        tie_break: pattern
            .tie_break()
            .saturating_mul(1_000_000)
            .saturating_add(source_order_balance),
    }
}

/// Equal-role pictures with the same canonical aspect share a measured image height.
/// Keep captions in their already measured allocations; shrink only pictures, never text.
/// Score the original disparity so wasteful hero tracks cannot win by shrinking every peer.
fn normalize_matching_media(
    groups: &[FlowGroup<'_>],
    placements: &mut [PlannedRegion],
    alignment: Option<wasmppt_deck::HorizontalAlignment>,
) -> u64 {
    let peers = groups
        .iter()
        .flat_map(|group| &group.units)
        .filter(|unit| matches!(unit.node.role, SemanticRole::Figure | SemanticRole::Diagram))
        .map(|unit| unit.node.id)
        .collect::<BTreeSet<_>>();
    let aspect = |size: PixelSize| {
        let (mut a, mut b) = (size.width, size.height);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        (size.width / a.max(1), size.height / a.max(1))
    };
    let mut heights = BTreeMap::<(u32, u32), (Emu, Emu, usize)>::new();
    for fragment in placements.iter().flat_map(|region| &region.fragments) {
        if !peers.contains(&fragment.source_node_id) {
            continue;
        }
        if let Some(media) = fragment
            .media
            .filter(|media| media.fit == ContentFit::Contain)
        {
            let height = media.visible_frame.height;
            heights
                .entry(aspect(media.source_size))
                .and_modify(|range| {
                    range.0 = range.0.min(height);
                    range.1 = range.1.max(height);
                    range.2 += 1;
                })
                .or_insert((height, height, 1));
        }
    }
    let loss = heights
        .values()
        .map(|(min, max, _)| {
            max.saturating_sub(*min).saturating_mul(1_000) as u64 / (*max).max(1) as u64
        })
        .sum();
    for fragment in placements
        .iter_mut()
        .flat_map(|region| &mut region.fragments)
    {
        if !peers.contains(&fragment.source_node_id) {
            continue;
        }
        if let Some(media) = fragment
            .media
            .filter(|media| media.fit == ContentFit::Contain)
        {
            let (height, _, count) = heights[&aspect(media.source_size)];
            if count < 2 {
                continue;
            }
            // Keep equal peers on the leading guide after reducing their height.
            let slot = EmuRect {
                height,
                ..media.slot
            };
            if let Some(normalized) = contain_aligned(slot, media.source_size, alignment) {
                fragment.frame = normalized.visible_frame;
                fragment.media = Some(normalized);
            }
        }
    }
    loss
}

fn width_penalty(preferred: Emu, available: Emu) -> u64 {
    if preferred <= available || preferred <= 0 {
        return 0;
    }
    u64::try_from(preferred.saturating_sub(available))
        .unwrap_or(u64::MAX)
        .saturating_mul(100)
        / u64::try_from(preferred).unwrap_or(u64::MAX).max(1)
}

fn inset_frame(frame: EmuRect, margins: wasmppt_deck::TextMargins) -> EmuRect {
    EmuRect {
        x: frame.x.saturating_add(margins.left),
        y: frame.y.saturating_add(margins.top),
        width: frame
            .width
            .saturating_sub(margins.left)
            .saturating_sub(margins.right)
            .max(1),
        height: frame
            .height
            .saturating_sub(margins.top)
            .saturating_sub(margins.bottom)
            .max(1),
    }
}

/// Allocate a snug contain slot at the lane's leading edge. The rounded-up
/// height keeps canonical containment width-limited, with at most one EMU of
/// vertical slack, so no centering offset can move the image off the guide.
fn contain_aligned(
    slot: EmuRect,
    source_size: PixelSize,
    alignment: Option<wasmppt_deck::HorizontalAlignment>,
) -> Option<MediaPlacement> {
    let measured = MediaPlacement::contain(slot, source_size)?;
    if matches!(
        alignment,
        None | Some(wasmppt_deck::HorizontalAlignment::Center)
    ) {
        return Some(measured);
    }
    let width = measured.visible_frame.width;
    let x = if alignment == Some(wasmppt_deck::HorizontalAlignment::End) {
        slot.x.saturating_add(slot.width.saturating_sub(width))
    } else {
        slot.x
    };
    let height = i64::try_from(
        (i128::from(width) * i128::from(source_size.height) + i128::from(source_size.width) - 1)
            / i128::from(source_size.width),
    )
    .ok()?;
    MediaPlacement::contain(
        EmuRect {
            x,
            width,
            height,
            ..slot
        },
        source_size,
    )
}

fn display_math_slot(
    available: EmuRect,
    source_size: PixelSize,
    font_size: u32,
    alignment: Option<wasmppt_deck::HorizontalAlignment>,
    center_vertically: bool,
) -> EmuRect {
    let natural = display_math_natural_size(source_size, font_size);
    let width = natural.width.min(available.width).max(1);
    let height = natural.height.min(available.height).max(1);
    EmuRect {
        x: match alignment.unwrap_or(wasmppt_deck::HorizontalAlignment::Center) {
            wasmppt_deck::HorizontalAlignment::Start => available.x,
            wasmppt_deck::HorizontalAlignment::Center => {
                available.x + (available.width - width) / 2
            }
            wasmppt_deck::HorizontalAlignment::End => available.x + available.width - width,
        },
        y: if center_vertically {
            available
                .y
                .saturating_add(available.height.saturating_sub(height) / 2)
        } else {
            available.y
        },
        width,
        height,
    }
}

fn cover_crop_penalty(size: PixelSize, frame: EmuRect) -> u64 {
    let image_width = u128::from(size.width);
    let image_height = u128::from(size.height);
    let frame_width = u128::try_from(frame.width.max(1)).unwrap_or(u128::MAX);
    let frame_height = u128::try_from(frame.height.max(1)).unwrap_or(u128::MAX);
    let (visible, complete) =
        if image_width.saturating_mul(frame_height) > frame_width.saturating_mul(image_height) {
            (
                frame_width.saturating_mul(image_height),
                frame_height.saturating_mul(image_width),
            )
        } else {
            (
                frame_height.saturating_mul(image_width),
                frame_width.saturating_mul(image_height),
            )
        };
    let loss = complete.saturating_sub(visible).saturating_mul(1_000) / complete.max(1);
    u64::try_from(loss).unwrap_or(u64::MAX)
}

fn contain_whitespace_penalty(media: MediaPlacement) -> u64 {
    if media.fit != ContentFit::Contain {
        return 0;
    }
    let slot_area = u128::try_from(media.slot.width.max(1))
        .unwrap_or(u128::MAX)
        .saturating_mul(u128::try_from(media.slot.height.max(1)).unwrap_or(u128::MAX));
    let visible_area = u128::try_from(media.visible_frame.width.max(1))
        .unwrap_or(u128::MAX)
        .saturating_mul(u128::try_from(media.visible_frame.height.max(1)).unwrap_or(u128::MAX));
    let unused = slot_area.saturating_sub(visible_area).saturating_mul(1_000) / slot_area.max(1);
    u64::try_from(unused).unwrap_or(u64::MAX)
}

fn preserves_media_relations(
    groups: &[FlowGroup<'_>],
    relations: &[MediaTextRelation],
    allow_weak_separation: bool,
    first_page_nodes: &[StableId],
) -> bool {
    let contains = |id| {
        first_page_nodes.contains(&id)
            || groups
                .iter()
                .flat_map(|group| &group.units)
                .any(|unit| unit.node.id == id)
    };
    relations.iter().all(|relation| {
        allow_weak_separation && !relation.explicit_caption
            || !contains(relation.media_node_id)
            || contains(relation.text_node_id)
    })
}

fn relation_penalty(
    relations: &[MediaTextRelation],
    placements: &[PlannedRegion],
    page_frame: EmuRect,
) -> u64 {
    relations.iter().fold(0u64, |penalty, relation| {
        let media = fragment_frame(placements, relation.media_node_id);
        let text = fragment_frame(placements, relation.text_node_id);
        let (Some(media), Some(text)) = (media, text) else {
            let strength = match relation.proximity {
                MediaTextProximity::SameParagraph => 4,
                MediaTextProximity::AdjacentBlocks => 2,
                MediaTextProximity::BlankSeparatedBlocks => 1,
            };
            return if media.is_some() != text.is_some() {
                penalty.saturating_add(2_000 * strength)
            } else {
                penalty
            };
        };
        let media_center = (
            media.x.saturating_add(media.width / 2),
            media.y.saturating_add(media.height / 2),
        );
        let text_center = (
            text.x.saturating_add(text.width / 2),
            text.y.saturating_add(text.height / 2),
        );
        let dx = media_center.0.abs_diff(text_center.0);
        let dy = media_center.1.abs_diff(text_center.1);
        let distance = dx.saturating_add(dy).saturating_mul(1_000)
            / page_frame
                .width
                .abs_diff(0)
                .saturating_add(page_frame.height.abs_diff(0))
                .max(1);
        let text_is_before = if dx >= dy {
            text_center.0 <= media_center.0
        } else {
            text_center.1 <= media_center.1
        };
        let expected_before = relation.text_side == MediaTextSide::BeforeMedia;
        let side_loss = if text_is_before == expected_before {
            0
        } else {
            250
        };
        let strength = if relation.explicit_caption {
            8
        } else {
            match relation.proximity {
                MediaTextProximity::SameParagraph => 4,
                MediaTextProximity::AdjacentBlocks => 2,
                MediaTextProximity::BlankSeparatedBlocks => 1,
            }
        };
        penalty.saturating_add(distance.saturating_add(side_loss).saturating_mul(strength))
    })
}

fn fragment_frame(placements: &[PlannedRegion], node_id: StableId) -> Option<EmuRect> {
    placements
        .iter()
        .flat_map(|region| &region.fragments)
        .find(|fragment| fragment.source_node_id == node_id)
        .map(|fragment| fragment.frame)
}

fn repeated_table_header_rows(
    node: &SemanticNode,
    slice: FragmentSlice,
    tables_on_page: &BTreeSet<StableId>,
) -> u32 {
    let (SemanticContent::Table(table), FragmentSlice::TableRows { start, .. }) =
        (&node.content, slice)
    else {
        return 0;
    };
    if !tables_on_page.contains(&node.id) && start >= table.header_rows {
        table.header_rows
    } else {
        0
    }
}

fn select_layout<'a>(
    slide: &LogicalSlide,
    template: &'a DeckTemplatePlan,
) -> Option<&'a TemplateLayout> {
    let find = |capability| {
        template
            .layouts
            .iter()
            .find(|layout| layout.capability == capability)
    };
    let content = find(TemplateLayoutCapability::ContentEnvelope);
    let preferred = match slide.kind {
        LogicalSlideKind::Title => TemplateLayoutCapability::Title,
        LogicalSlideKind::Content
            if !slide.nodes.first().is_some_and(|node| {
                matches!(node.role, SemanticRole::Title | SemanticRole::Section)
            }) && slide.nodes.iter().any(|node| {
                matches!(
                    node.role,
                    SemanticRole::Statement | SemanticRole::Quote | SemanticRole::DisplayMath
                )
            }) =>
        {
            TemplateLayoutCapability::Statement
        }
        LogicalSlideKind::Content => return content,
    };
    let Some(layout) = find(preferred) else {
        return content;
    };
    let regions = layout_regions(layout, template);
    let (headers, body) = split_headers(&slide.nodes, preferred);
    // Only the heading can occupy the fixed title slot. All other blocks
    // share the primary flow, even when a heading slot accepts their role.
    let fits = headers
        .iter()
        .all(|node| compatible_region(node, &regions).is_some())
        && primary_region(preferred, &regions)
            .is_some_and(|region| body.iter().all(|node| accepts_flow(region, node)));
    if fits {
        Some(layout)
    } else {
        content.or(Some(layout))
    }
}

fn accepts_flow(region: &TemplateRegion, node: &SemanticNode) -> bool {
    region.accepts.contains(&node.role)
        && match &node.content {
            SemanticContent::Children(children) => {
                children.iter().all(|child| accepts_flow(region, child))
            }
            _ => true,
        }
}

fn layout_regions<'a>(
    layout: &TemplateLayout,
    template: &'a DeckTemplatePlan,
) -> Vec<&'a TemplateRegion> {
    let by_id = template
        .regions
        .iter()
        .map(|region| (region.id, region))
        .collect::<BTreeMap<_, _>>();
    layout
        .region_ids
        .iter()
        .filter_map(|id| by_id.get(id).copied())
        .collect()
}

fn split_headers(
    nodes: &[SemanticNode],
    layout: TemplateLayoutCapability,
) -> (Vec<&SemanticNode>, &[SemanticNode]) {
    let header_count = usize::from(nodes.first().is_some_and(|node| match layout {
        TemplateLayoutCapability::Title => node.role == SemanticRole::Title,
        TemplateLayoutCapability::Statement => false,
        TemplateLayoutCapability::ContentEnvelope => {
            matches!(node.role, SemanticRole::Title | SemanticRole::Section)
        }
    }));
    (
        nodes[..header_count].iter().collect(),
        &nodes[header_count..],
    )
}

fn primary_region<'a>(
    layout: TemplateLayoutCapability,
    regions: &[&'a TemplateRegion],
) -> Option<&'a TemplateRegion> {
    let preferred = match layout {
        TemplateLayoutCapability::Title => RegionRole::Subtitle,
        TemplateLayoutCapability::ContentEnvelope => RegionRole::Body,
        TemplateLayoutCapability::Statement => RegionRole::Statement,
    };
    regions
        .iter()
        .copied()
        .find(|region| region.role == preferred)
        .or_else(|| {
            regions
                .iter()
                .copied()
                .find(|region| !region.accepts.is_empty())
        })
}

fn compatible_region<'a>(
    node: &SemanticNode,
    regions: &[&'a TemplateRegion],
) -> Option<&'a TemplateRegion> {
    let preferred = match node.role {
        SemanticRole::Title | SemanticRole::Section => RegionRole::Title,
        SemanticRole::Subtitle => RegionRole::Subtitle,
        SemanticRole::Statement | SemanticRole::Quote | SemanticRole::DisplayMath => {
            RegionRole::Statement
        }
        SemanticRole::Figure | SemanticRole::Gallery | SemanticRole::Diagram => RegionRole::Media,
        SemanticRole::Caption | SemanticRole::Credit => RegionRole::Caption,
        SemanticRole::Table => RegionRole::Table,
        SemanticRole::Chart => RegionRole::Chart,
        SemanticRole::Code => RegionRole::Code,
        _ => RegionRole::Body,
    };
    regions
        .iter()
        .copied()
        .find(|region| region.role == preferred && region.accepts.contains(&node.role))
        .or_else(|| {
            regions
                .iter()
                .copied()
                .find(|region| region.accepts.contains(&node.role))
        })
}

fn planned_region(
    region: &TemplateRegion,
    placement: RegionPlacement,
    node: &SemanticNode,
    slice: FragmentSlice,
    choice: FragmentPlacement,
) -> PlannedRegion {
    let FragmentPlacement {
        frame,
        font_size,
        media,
        repeat_table_header_rows,
    } = choice;
    let planned_region_frame = media.map_or(frame, |media| media.slot);
    PlannedRegion {
        template_region_id: region.id,
        placement,
        frame: planned_region_frame,
        fragments: vec![PlannedFragment {
            table_row_heights: Vec::new(),
            id: PlannedFragment::expected_id(node.id, slice),
            source_node_id: node.id,
            slice,
            frame,
            type_choice: TypeChoice {
                font_size: if is_text(node) { font_size } else { 0 },
            },
            media,
            repeat_table_header_rows,
        }],
    }
}

#[derive(Clone, Copy)]
struct FragmentPlacement {
    frame: EmuRect,
    font_size: u32,
    media: Option<MediaPlacement>,
    repeat_table_header_rows: u32,
}

fn content_fit(_pattern: Pattern, node: &SemanticNode, _gallery_item: bool) -> ContentFit {
    if matches!(
        node.content,
        SemanticContent::Image(_) | SemanticContent::Svg(_) | SemanticContent::Chart(_)
    ) {
        ContentFit::Contain
    } else {
        ContentFit::None
    }
}

fn push_coalesced_region(regions: &mut Vec<PlannedRegion>, next: PlannedRegion) {
    let Some(previous) = regions.last_mut() else {
        regions.push(next);
        return;
    };
    if previous.template_region_id != next.template_region_id
        || previous.placement != next.placement
        || previous.fragments.len() != 1
        || next.fragments.len() != 1
    {
        regions.push(next);
        return;
    }
    let previous_fragment = &mut previous.fragments[0];
    let next_fragment = &next.fragments[0];
    let Some(slice) = contiguous_slice(previous_fragment.slice, next_fragment.slice) else {
        regions.push(next);
        return;
    };
    if previous_fragment.source_node_id != next_fragment.source_node_id
        || previous_fragment.type_choice != next_fragment.type_choice
        || previous_fragment.media != next_fragment.media
        || previous_fragment.frame.x != next_fragment.frame.x
        || previous_fragment.frame.width != next_fragment.frame.width
        || (previous_fragment.repeat_table_header_rows != next_fragment.repeat_table_header_rows
            && next_fragment.repeat_table_header_rows != 0)
    {
        regions.push(next);
        return;
    }
    let Some(bottom) = next_fragment
        .frame
        .y
        .checked_add(next_fragment.frame.height)
    else {
        regions.push(next);
        return;
    };
    let height = bottom.saturating_sub(previous_fragment.frame.y);
    previous_fragment.slice = slice;
    previous_fragment.id = PlannedFragment::expected_id(previous_fragment.source_node_id, slice);
    previous_fragment.frame.height = height;
    previous.frame.height = height;
}

fn contiguous_slice(left: FragmentSlice, right: FragmentSlice) -> Option<FragmentSlice> {
    match (left, right) {
        (
            FragmentSlice::Text { start, end },
            FragmentSlice::Text {
                start: right_start,
                end: right_end,
            },
        ) if end == right_start => Some(FragmentSlice::Text {
            start,
            end: right_end,
        }),
        (
            FragmentSlice::ListItems { start, end },
            FragmentSlice::ListItems {
                start: right_start,
                end: right_end,
            },
        ) if end == right_start => Some(FragmentSlice::ListItems {
            start,
            end: right_end,
        }),
        (
            FragmentSlice::TableRows { start, end },
            FragmentSlice::TableRows {
                start: right_start,
                end: right_end,
            },
        ) if end == right_start => Some(FragmentSlice::TableRows {
            start,
            end: right_end,
        }),
        (
            FragmentSlice::CodeLines { start, end },
            FragmentSlice::CodeLines {
                start: right_start,
                end: right_end,
            },
        ) if end == right_start => Some(FragmentSlice::CodeLines {
            start,
            end: right_end,
        }),
        _ => None,
    }
}

fn is_text(node: &SemanticNode) -> bool {
    matches!(
        node.content,
        SemanticContent::Text(_)
            | SemanticContent::List(_)
            | SemanticContent::Table(_)
            | SemanticContent::Code(_)
    )
}

fn font_risk(node: StableId) -> DeckDiagnostic {
    DeckDiagnostic {
        code: DeckDiagnosticCode::PLAN_FONT_RISK,
        severity: DiagnosticSeverity::Warning,
        message: "exact font bytes are unavailable; layout used observable fallback metrics"
            .to_owned(),
        source: None,
        node_id: Some(node),
        page_id: None,
    }
}

fn measure_error(failure: MeasureError, node: StableId) -> PlanError {
    match failure {
        MeasureError::WorkLimit => error(
            DeckDiagnosticCode::PLAN_WORK_LIMIT,
            "font measurement count exceeds the configured planning bound",
            Some(node),
        ),
    }
}

fn error(code: DeckDiagnosticCode, message: &str, node_id: Option<StableId>) -> PlanError {
    PlanError {
        code,
        diagnostics: vec![DeckDiagnostic {
            code,
            severity: DiagnosticSeverity::Error,
            message: message.to_owned(),
            source: None,
            node_id,
            page_id: None,
        }],
    }
}

fn plan_id(
    spec: &DeckSpec,
    template: &DeckTemplatePlan,
    fonts: &FontCatalog,
    policy: &PlannerPolicy,
    limits: &DeckLimits,
) -> StableId {
    let mut digest = Sha256::new();
    digest.update(b"wasmppt/deck-layout/plan/v18\0");
    match spec.encode(limits) {
        Ok(encoded) => digest.update(Sha256::digest(encoded)),
        Err(_) => digest.update(spec.id.as_bytes()),
    }
    digest.update(template.id.as_bytes());
    digest.update(template.cache_key);
    digest.update(fonts.identity);
    digest.update(policy.readable_floor.to_le_bytes());
    digest.update(policy.readable_media_floor.to_le_bytes());
    digest.update(policy.max_cover_crop_per_mille.to_le_bytes());
    digest.update(policy.font_step.to_le_bytes());
    digest.update(policy.gap.to_le_bytes());
    digest.update((policy.limits.max_font_faces as u64).to_le_bytes());
    digest.update((policy.limits.max_font_bytes as u64).to_le_bytes());
    digest.update((policy.limits.max_flow_units as u64).to_le_bytes());
    digest.update((policy.limits.max_candidate_assignments as u64).to_le_bytes());
    digest.update((policy.limits.max_candidates_per_position as u64).to_le_bytes());
    digest.update((policy.limits.max_measurements as u64).to_le_bytes());
    digest.update((policy.limits.max_dynamic_states as u64).to_le_bytes());
    let bytes = digest.finalize();
    let mut id = [0; 16];
    id.copy_from_slice(&bytes[..16]);
    StableId::from_bytes(id)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use wasmppt_deck::{
        DeckResource, ImageContent, ListContent, ListItem, PixelSize, PlaceholderIdentity,
        ResourceKind, RichText, RichTextRun, SourceRange, SplitPolicy, TableCell, TableColumn,
        TableContent, TableRow, TemplateTextLevel, TemplateTheme, TextMargins, TextMarks,
    };

    use super::*;

    const PAGE: wasmppt_deck::EmuSize = wasmppt_deck::EmuSize {
        width: 10_000_000,
        height: 7_500_000,
    };

    #[test]
    fn adding_a_small_table_does_not_change_an_unconstrained_body_paragraph() {
        for purpose in [
            PresentationPurpose::Conference,
            PresentationPurpose::Seminar,
            PresentationPurpose::Handout,
        ] {
            let mut sizes = Vec::new();
            for with_table in [false, true] {
                let mut nodes = vec![
                    text_node(3, SemanticRole::Title, SplitPolicy::Never, "Shared heading"),
                    text_node(
                        4,
                        SemanticRole::Prose,
                        SplitPolicy::Text,
                        "The same short body paragraph.",
                    ),
                ];
                if with_table {
                    nodes.push(table_node(5, 2, 1));
                }
                let mut spec = spec(nodes);
                spec.layout.presentation = purpose;
                let mut template = template(5_500_000);
                template.regions[1].generation_frame = Some(template.regions[1].frame);
                let plan = DeckPlanner::default()
                    .plan(&spec, &template, &FontCatalog::default(), &limits())
                    .unwrap();
                assert_eq!(plan.pages.len(), 1);
                let body = fragments(&plan.pages[0])
                    .find(|f| f.source_node_id == id(4))
                    .unwrap();
                sizes.push(body.type_choice.font_size);
                assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
            }
            assert_eq!(sizes, vec![purpose.typography().1 + 400; 2], "{purpose:?}");
        }
    }

    #[test]
    fn authored_generated_role_sizes_survive_mixed_content_and_purpose_changes() {
        for purpose in [
            PresentationPurpose::Conference,
            PresentationPurpose::Seminar,
            PresentationPurpose::Handout,
        ] {
            let mut spec = spec(vec![
                text_node(
                    3,
                    SemanticRole::Title,
                    SplitPolicy::Never,
                    "Authored profile",
                ),
                text_node(
                    4,
                    SemanticRole::Prose,
                    SplitPolicy::Text,
                    "A short body paragraph.",
                ),
                table_node(5, 2, 1),
                text_node(
                    6,
                    SemanticRole::Caption,
                    SplitPolicy::Never,
                    "A short caption.",
                ),
            ]);
            spec.layout.presentation = purpose;
            let mut template = template(5_500_000);
            let region = &mut template.regions[1];
            region.generation_frame = Some(region.frame);
            region.minimum_font_size = 2100;
            region.generation_style.body_font_size = Some(2700);
            region.generation_style.table_font_size = Some(2300);
            region.generation_style.caption_font_size = Some(1700);
            let plan = DeckPlanner::default()
                .plan(&spec, &template, &FontCatalog::default(), &limits())
                .unwrap();
            assert_eq!(plan.pages.len(), 1);
            for (node, expected) in [(4, 2700), (5, 2300), (6, 1700)] {
                let fragment = fragments(&plan.pages[0])
                    .find(|f| f.source_node_id == id(node))
                    .unwrap();
                assert_eq!(
                    fragment.type_choice.font_size, expected,
                    "{purpose:?}, node {node}"
                );
            }
            assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
        }
    }

    #[test]
    fn every_order_of_prose_table_image_formula_and_list_retains_source_flow() {
        fn permutations(values: &mut [usize], at: usize, output: &mut Vec<Vec<usize>>) {
            if at == values.len() {
                output.push(values.to_vec());
                return;
            }
            for index in at..values.len() {
                values.swap(at, index);
                permutations(values, at + 1, output);
                values.swap(at, index);
            }
        }
        let blocks = [
            text_node(
                10,
                SemanticRole::Prose,
                SplitPolicy::Text,
                "Measured evidence precedes the interpretation of this result.",
            ),
            table_node(4, 3, 1),
            figure_node(5, 90, "Measured figure"),
            SemanticNode {
                id: id(6),
                source: range(60),
                role: SemanticRole::DisplayMath,
                split: SplitPolicy::Never,
                content: SemanticContent::Svg(wasmppt_deck::SvgContent {
                    resource_id: id(91),
                    fallback_resource_id: None,
                    source_text: Some("y=mx+b".into()),
                }),
            },
            list_node(7, 2),
        ];
        let resources = vec![
            DeckResource {
                id: id(90),
                kind: ResourceKind::RasterImage,
                media_type: "image/png".into(),
                bytes: vec![1].into(),
                intrinsic_size: Some(PixelSize {
                    width: 1600,
                    height: 900,
                }),
            },
            DeckResource {
                id: id(91),
                kind: ResourceKind::Svg,
                media_type: "image/svg+xml".into(),
                bytes: br#"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="24"/>"#
                    .to_vec()
                    .into(),
                intrinsic_size: Some(PixelSize {
                    width: 120,
                    height: 24,
                }),
            },
        ];
        let mut orders = Vec::new();
        permutations(&mut [0, 1, 2, 3, 4], 0, &mut orders);
        assert_eq!(orders.len(), 120);
        for order in orders {
            let mut nodes = vec![text_node(
                3,
                SemanticRole::Title,
                SplitPolicy::Never,
                "Mixed order",
            )];
            nodes.extend(order.iter().map(|index| blocks[*index].clone()));
            let expected = nodes.iter().skip(1).map(|node| node.id).collect::<Vec<_>>();
            let spec = spec_with_resources(nodes, resources.clone());
            let mut template = template(4_500_000);
            template.regions[1].generation_frame = Some(template.regions[1].frame);
            template.regions[1].generation_style.media_alignment =
                Some(wasmppt_deck::HorizontalAlignment::Start);
            template.regions[1].generation_style.math_alignment =
                Some(wasmppt_deck::HorizontalAlignment::Start);
            let plan = DeckPlanner::default()
                .plan(&spec, &template, &FontCatalog::default(), &limits())
                .unwrap();
            assert!(plan.failed_slides.is_empty(), "order {order:?}");
            assert!(
                validate_deck_plan(&spec, &template, &plan, &limits()).is_valid(),
                "order {order:?}"
            );
            let mut observed = plan
                .pages
                .iter()
                .flat_map(fragments)
                .filter(|f| f.source_node_id != id(3))
                .map(|f| f.source_node_id)
                .collect::<Vec<_>>();
            observed.dedup();
            assert_eq!(observed, expected, "order {order:?}");
            let columns = plan
                .pages
                .iter()
                .map(|page| page.topology.slot_count)
                .collect::<BTreeSet<_>>();
            assert_eq!(columns.len(), 1);
            for page in &plan.pages {
                let flow = page
                    .regions
                    .iter()
                    .filter(|region| region.fragments.iter().all(|f| f.source_node_id != id(3)))
                    .collect::<Vec<_>>();
                for pair in flow.windows(2) {
                    let (RegionPlacement::Slot(before), RegionPlacement::Slot(after)) =
                        (pair[0].placement, pair[1].placement)
                    else {
                        panic!("body must use flow lanes")
                    };
                    assert!(
                        before <= after,
                        "order {order:?}: columns must read left to right"
                    );
                    if before == after {
                        assert!(pair[1].frame.y >= pair[0].frame.y + pair[0].frame.height);
                    }
                }
                for media in fragments(page).filter_map(|f| f.media) {
                    assert_eq!(media.fit, ContentFit::Contain);
                    let error = (i128::from(media.visible_frame.width)
                        * i128::from(media.source_size.height)
                        - i128::from(media.visible_frame.height)
                            * i128::from(media.source_size.width))
                    .abs();
                    assert!(
                        error <= i128::from(media.source_size.width.max(media.source_size.height))
                    );
                }
            }
        }
    }

    #[test]
    fn compact_wrapped_table_rows_keep_their_measured_individual_heights() {
        let mut table = table_node(4, 2, 1);
        if let SemanticContent::Table(content) = &mut table.content {
            let mut column = content.columns[0].clone();
            column.id = id(41);
            content.columns.push(column);
            for (index, row) in content.rows.iter_mut().enumerate() {
                row.cells[0].content.runs[0].text =
                    if index == 0 { "H" } else { "alpha beta" }.into();
                let mut cell = row.cells[0].clone();
                cell.id = id(85 + index as u8);
                row.cells.push(cell);
            }
        }
        let spec = spec(vec![table]);
        let mut template = template(5_500_000);
        let region = &mut template.regions[1];
        region.frame.width = 2_200_000;
        region.minimum_font_size = 2000;
        region.text_levels[0].font_size = Some(2000);
        region.margins = TextMargins::default();
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty());
        let fragment = fragments(&plan.pages[0])
            .find(|f| f.source_node_id == id(4))
            .unwrap();
        assert_eq!(fragment.table_row_heights, [416_560, 736_600]);
        assert_eq!(
            fragment.table_row_heights.iter().sum::<i64>(),
            fragment.frame.height
        );
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
        let encoded = plan.encode(&limits()).unwrap();
        assert_eq!(DeckPlan::decode(&encoded, &limits()).unwrap(), plan);
        let mut invalid = plan.clone();
        invalid.pages[0].regions[0].fragments[0].table_row_heights[1] += 1;
        assert!(!validate_deck_plan(&spec, &template, &invalid, &limits()).is_valid());
    }

    #[test]
    fn caption_spacing_stays_with_its_subject_and_not_the_following_block() {
        let mut template = template(5_500_000);
        let region = &mut template.regions[1];
        region.generation_style.block_gap = Some(228_600);
        region.generation_style.caption_gap = Some(76_200);
        let planner = DeckPlanner::default();
        let figure = figure_node(4, 90, "Figure");
        let other = figure_node(5, 91, "Another figure");
        let caption = text_node(6, SemanticRole::Caption, SplitPolicy::Never, "Caption");
        let prose = text_node(7, SemanticRole::Prose, SplitPolicy::Text, "Next paragraph.");
        let table = table_node(8, 2, 1);
        let relations = [MediaTextRelation {
            media_node_id: figure.id,
            text_node_id: caption.id,
            proximity: MediaTextProximity::AdjacentBlocks,
            text_side: MediaTextSide::AfterMedia,
            explicit_caption: true,
        }];
        for (before, after) in [(&figure, &caption), (&caption, &figure)] {
            assert_eq!(
                planner.block_gap(region, Some(before), Some(after), &relations),
                76_200
            );
        }
        for (before, after) in [
            (&caption, &prose),
            (&caption, &table),
            (&caption, &other),
            (&other, &caption),
        ] {
            assert_eq!(
                planner.block_gap(region, Some(before), Some(after), &relations),
                228_600
            );
        }
        let shared = [
            relations[0].clone(),
            MediaTextRelation {
                media_node_id: other.id,
                ..relations[0].clone()
            },
        ];
        for relations in [shared.clone(), [shared[1].clone(), shared[0].clone()]] {
            for subject in [&figure, &other] {
                assert_eq!(
                    planner.block_gap(region, Some(subject), Some(&caption), &relations),
                    76_200
                );
                assert_eq!(
                    planner.block_gap(region, Some(&caption), Some(subject), &relations),
                    76_200
                );
            }
        }
        assert_eq!(
            planner.block_gap(region, Some(&figure), Some(&caption), &[]),
            76_200
        );
        assert_eq!(
            planner.block_gap(region, Some(&caption), Some(&other), &[]),
            228_600
        );
    }

    #[test]
    fn long_table_tokens_are_measured_or_diagnosed_without_panicking() {
        for text in [
            "x".repeat(49),
            format!("https://example.com/{}", "long-path".repeat(20)),
        ] {
            let mut table = table_node(4, 1, 0);
            if let SemanticContent::Table(content) = &mut table.content {
                content.rows[0].cells[0].content.runs[0].text = text;
            }
            let spec = spec(vec![table]);
            let template = template(5_500_000);
            let plan = DeckPlanner::default()
                .plan(&spec, &template, &FontCatalog::default(), &limits())
                .unwrap();
            assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
        }
    }

    #[test]
    fn long_caption_gallery_can_continue_with_one_figure_per_page() {
        let mut spec = gallery_spec(&[(1000, 1000); 2]);
        let gallery = &mut spec.logical_slides[0].nodes[1];
        if let SemanticContent::Children(children) = &mut gallery.content {
            let originals = std::mem::take(children);
            for (index, mut figure) in originals.into_iter().enumerate() {
                figure.source = range(410 + index as u32 * 40);
                children.push(figure);
                let mut caption = text_node(
                    30 + index as u8,
                    SemanticRole::Caption,
                    SplitPolicy::Never,
                    &"Caption detail describing the source and result. ".repeat(24),
                );
                caption.source = range(430 + index as u32 * 40);
                children.push(caption);
            }
        }
        let mut template = template(5_500_000);
        template.regions[1].generation_frame = Some(template.regions[1].frame);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty());
        assert_eq!(plan.pages.len(), 2);
        for page in &plan.pages {
            assert_eq!(fragments(page).filter(|f| f.media.is_some()).count(), 1);
        }
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn a_narrow_table_can_share_a_two_column_page_with_surrounding_prose() {
        let mut nodes = vec![text_node(
            3,
            SemanticRole::Title,
            SplitPolicy::Never,
            "Mixed flow",
        )];
        for index in 0..10 {
            nodes.push(text_node(
                10 + index,
                SemanticRole::Prose,
                SplitPolicy::Text,
                "Observation: matched conditions.",
            ));
            if index == 3 {
                nodes.push(table_node(4, 3, 1));
            }
        }
        let spec = spec(nodes);
        let mut template = template(5_500_000);
        template.regions[1].generation_frame = Some(template.regions[1].frame);
        template.regions[1].generation_style.block_gap = Some(152_400);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty());
        assert_eq!(plan.pages.len(), 1);
        assert_eq!(plan.pages[0].topology.kind, LayoutTopology::FlowColumns);
        assert_eq!(plan.pages[0].topology.slot_count, 2);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn short_tables_follow_content_width_and_long_tables_stay_inside_the_lane() {
        let mut widths = Vec::new();
        for text in [
            "0.42",
            "A longer measured result under matched sampling conditions",
            "A long explanation of the measured result under matched sampling conditions with a detailed uncertainty interval and a careful analysis of the limitations of the data.",
        ] {
            let mut table = table_node(4, 3, 1);
            if let SemanticContent::Table(content) = &mut table.content {
                content.rows[1].cells[0].content.runs[0].text = text.to_owned();
            }
            let spec = spec(vec![table]);
            let template = template(5_500_000);
            let plan = DeckPlanner::default()
                .plan(&spec, &template, &FontCatalog::default(), &limits())
                .unwrap();
            assert!(plan.failed_slides.is_empty());
            assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
            let frame = fragment_frame(&plan.pages[0].regions, id(4)).unwrap();
            assert_eq!(frame.x, template.regions[1].frame.x);
            assert!(frame.width <= template.regions[1].frame.width);
            widths.push(frame.width);
        }
        assert!(widths[0] < widths[1]);
        assert!(widths[0] < template(5_500_000).regions[1].frame.width / 2);
    }

    #[test]
    fn paragraph_list_and_table_boundaries_share_one_template_gap() {
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Spacing"),
            text_node(
                4,
                SemanticRole::Prose,
                SplitPolicy::Text,
                "Before the list.",
            ),
            list_node(5, 2),
            table_node(6, 2, 1),
            text_node(
                7,
                SemanticRole::Prose,
                SplitPolicy::Text,
                "After the table.",
            ),
        ]);
        let mut template = template(5_500_000);
        template.regions[1].generation_style.block_gap = Some(152_400);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert_eq!(plan.pages.len(), 1);
        for pair in [4, 5, 6, 7].windows(2) {
            let before = fragment_frame(&plan.pages[0].regions, id(pair[0])).unwrap();
            let after = fragment_frame(&plan.pages[0].regions, id(pair[1])).unwrap();
            assert_eq!(
                after.y - before.y - before.height,
                152_400,
                "boundary {pair:?}"
            );
        }
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn media_text_width_demand_reserves_composed_paragraph_indentation() {
        let mut copy = list_node(4, 2);
        if let SemanticContent::List(list) = &mut copy.content {
            for item in &mut list.items {
                if let SemanticContent::Text(text) = &mut item.blocks[0].content {
                    text.runs[0].text = "Observation 1".into();
                }
            }
        }
        let spec = spec_with_resources(
            vec![copy, figure_node(5, 9, "Figure")],
            vec![DeckResource {
                id: id(9),
                kind: ResourceKind::RasterImage,
                media_type: "image/png".into(),
                bytes: vec![1].into(),
                intrinsic_size: Some(PixelSize {
                    width: 640,
                    height: 360,
                }),
            }],
        );
        let template = template(5_000_000);
        let region = &template.regions[1];
        let fonts = FontCatalog::default();
        let policy = PlannerPolicy::default();
        let mut measurer = Measurer::new(&fonts, &spec, &policy.limits);
        let nodes = &spec.logical_slides[0].nodes;
        let units = build_flow(nodes, &[], 100).unwrap();
        let groups = group_units(&units);
        let demand = media_text_demand(&groups, region, &mut measurer)
            .unwrap()
            .unwrap();
        let measured = measurer
            .measure(
                &nodes[0],
                FragmentSlice::ListItems { start: 0, end: 1 },
                region,
                region.frame,
                2000,
                0,
            )
            .unwrap();
        let (margin, indent) =
            wasmppt_deck::paragraph_indentation(region.text_levels.first(), 0, false);
        let inset = margin.max(margin + indent).max(0);
        assert!(demand.text_min_width >= measured.width.min + inset);
        assert!(demand.text_preferred_width >= measured.width.preferred + inset);
    }

    #[test]
    fn single_list_image_pair_keeps_source_order_in_both_orientations() {
        for reversed in [false, true] {
            let mut nodes = vec![list_node(4, 2), figure_node(5, 9, "Figure")];
            if reversed {
                nodes.reverse();
            }
            let spec = spec_with_resources(
                nodes,
                vec![DeckResource {
                    id: id(9),
                    kind: ResourceKind::RasterImage,
                    media_type: "image/png".into(),
                    bytes: vec![1].into(),
                    intrinsic_size: Some(PixelSize {
                        width: 640,
                        height: 360,
                    }),
                }],
            );
            let template = template(5_000_000);
            let plan = DeckPlanner::default()
                .plan(&spec, &template, &FontCatalog::default(), &limits())
                .unwrap();
            assert_eq!(plan.pages.len(), 1);
            let placements = &plan.pages[0].regions;
            let text = fragment_frame(placements, id(4)).unwrap();
            let image = fragment_frame(placements, id(5)).unwrap();
            assert!(
                if reversed {
                    image.x + image.width <= text.x
                } else {
                    text.x + text.width <= image.x
                },
                "reversed={reversed}: {text:?}, {image:?}"
            );
            assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
        }
    }

    #[test]
    fn generated_image_list_gutters_fit_both_source_orders_and_preserve_custom_policy() {
        for (width, height) in [(400, 100), (160, 90), (100, 100), (75, 100), (100, 400)] {
            for image_first in [true, false] {
                for generated in [true, false] {
                    let mut nodes = vec![list_node(4, 2), figure_node(5, 9, "Figure")];
                    if image_first {
                        nodes.reverse();
                    }
                    let spec = spec_with_resources(
                        nodes,
                        vec![DeckResource {
                            id: id(9),
                            kind: ResourceKind::RasterImage,
                            media_type: "image/png".into(),
                            bytes: vec![1].into(),
                            intrinsic_size: Some(PixelSize { width, height }),
                        }],
                    );
                    let mut template = template(5_000_000);
                    if generated {
                        template.regions[1].generation_frame = Some(template.regions[1].frame);
                        template.regions[1].generation_style.media_alignment =
                            Some(wasmppt_deck::HorizontalAlignment::Start);
                        template.regions[1].generation_style.column_gap = Some(182_880);
                        template.regions[1].generation_style.min_text_width_percent = Some(25);
                    }
                    let planner = DeckPlanner::default();
                    let plan = planner
                        .plan(&spec, &template, &FontCatalog::default(), &limits())
                        .unwrap();
                    assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
                    assert_eq!(plan.pages.len(), 1);
                    let page = &plan.pages[0];
                    let text = fragment_frame(&page.regions, id(4)).unwrap();
                    let image = fragment_frame(&page.regions, id(5)).unwrap();
                    let gap = if image_first {
                        text.x - image.x - image.width
                    } else {
                        image.x - text.x - text.width
                    };
                    let minimum = if generated {
                        182_880
                    } else {
                        planner.policy.gap
                    };
                    assert!(
                        gap >= minimum,
                        "{width}x{height} image_first={image_first} generated={generated}: {gap}"
                    );
                    if generated {
                        assert!(
                            text.width * 4 >= template.regions[1].frame.width,
                            "text lane below one quarter: {text:?}"
                        );
                        assert!(gap <= minimum + 2, "visible gutter is too wide: {gap}");
                        if image_first {
                            assert_eq!(image.x, template.regions[1].frame.x);
                        }
                    }
                    if !generated {
                        assert!(
                            fragments(page)
                                .filter(|fragment| fragment.source_node_id == id(4))
                                .all(|fragment| fragment.type_choice.font_size == 2000)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn serious_prose_uses_host_measurement_through_final_physical_lanes() {
        let first = "I finally built something to replace Obsidian. I wanted something fast, without folders or tags. Two days after building it, I no longer use Obsidian. One reason this was possible, I think, is that I hardly used any Obsidian plugins.";
        let repeated = "A personal wiki where I write whatever comes to mind: diaries, technology/programming, HCI/UX/design, philosophy/ethics, and more. Welcome :)";
        for purpose in [
            PresentationPurpose::Conference,
            PresentationPurpose::Seminar,
            PresentationPurpose::Handout,
        ] {
            let mut nodes = vec![text_node(
                3,
                SemanticRole::Title,
                SplitPolicy::Never,
                "Serious",
            )];
            nodes.extend(
                std::iter::once(first)
                    .chain(std::iter::repeat_n(repeated, 8))
                    .enumerate()
                    .map(|(index, copy)| {
                        text_node(
                            4 + index as u8,
                            SemanticRole::Prose,
                            SplitPolicy::Text,
                            copy,
                        )
                    }),
            );
            let mut spec = spec(nodes);
            spec.layout.presentation = purpose;
            let mut template = template(5_000_000);
            template.regions[1].generation_frame = Some(template.regions[1].frame);
            let calls = std::cell::Cell::new(0usize);
            // A wide host face must determine body geometry, not just the title.
            let host = |text: &str, style: InlineTextStyle<'_>| {
                if text.contains("wiki") {
                    calls.set(calls.get() + 1);
                }
                Some(text.chars().count() as i64 * i64::from(style.font_size) * 80)
            };
            let plan = DeckPlanner::default()
                .plan_with_inline_measurer(
                    &spec,
                    &template,
                    &FontCatalog::default(),
                    &limits(),
                    Some(&host),
                )
                .unwrap();
            assert!(plan.failed_slides.is_empty());
            assert!(
                calls.get() > 0,
                "whole planner must measure ordinary prose with the host"
            );
            assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
            for page in &plan.pages {
                let sizes = fragments(page)
                    .filter(|fragment| fragment.source_node_id != id(3))
                    .map(|fragment| fragment.type_choice.font_size)
                    .collect::<BTreeSet<_>>();
                assert_eq!(sizes.len(), 1, "comparable final body lanes share one font");
            }
        }
    }

    #[test]
    fn body_uses_same_preferred_maximum_when_content_fits_and_preserves_custom_styles() {
        for purpose in [
            PresentationPurpose::Conference,
            PresentationPurpose::Seminar,
            PresentationPurpose::Handout,
        ] {
            let mut template = template(5_000_000);
            template.regions[1].generation_frame = Some(template.regions[1].frame);
            let mut sizes = Vec::new();
            for count in [2, 8] {
                let mut spec = spec(vec![list_node(4, count)]);
                spec.layout.presentation = purpose;
                let plan = DeckPlanner::default()
                    .plan(&spec, &template, &FontCatalog::default(), &limits())
                    .unwrap();
                assert_eq!(plan.pages.len(), 1);
                let body = plan.pages[0]
                    .regions
                    .iter()
                    .flat_map(|region| &region.fragments)
                    .collect::<Vec<_>>();
                let size = body[0].type_choice.font_size;
                assert!(size >= purpose.typography().2 && size <= purpose.typography().1 + 400);
                sizes.push(size);
                assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
            }
            assert_eq!(sizes, vec![purpose.typography().1 + 400; 2], "{purpose:?}");
            template.regions[1].generation_frame = None;
            let plan = DeckPlanner::default()
                .plan(
                    &spec(vec![list_node(4, 2)]),
                    &template,
                    &FontCatalog::default(),
                    &limits(),
                )
                .unwrap();
            assert_eq!(
                plan.pages[0].regions[0].fragments[0].type_choice.font_size,
                2000
            );
        }
    }

    #[test]
    fn fixed_physical_lanes_shrink_only_at_overflow_to_the_largest_measured_step() {
        for purpose in [
            PresentationPurpose::Conference,
            PresentationPurpose::Seminar,
            PresentationPurpose::Handout,
        ] {
            for width in [9_000_000, 4_400_000] {
                let mut template = template(2_000_000);
                let region = &mut template.regions[1];
                region.frame.width = width;
                region.margins = wasmppt_deck::TextMargins::default();
                region.generation_frame = Some(region.frame);
                region.minimum_font_size = purpose.typography().2;
                let maximum = purpose.typography().1 + 400;
                for level in &mut region.text_levels {
                    level.font_size = Some(maximum);
                }
                let planner = DeckPlanner::default();
                let fonts = FontCatalog::default();
                let frame = region.frame;
                let mut previous = maximum;
                let mut saw_overflow = false;
                for count in 1..=40 {
                    let spec = spec(vec![list_node(4, count)]);
                    let node = &spec.logical_slides[0].nodes[0];
                    let units = build_flow(&spec.logical_slides[0].nodes, &[], 100).unwrap();
                    let groups = group_units(&units);
                    let merged = rendering_runs(&groups, &vec![0; groups.len()]);
                    let group = &merged[0].0;
                    let mut measurer = Measurer::new(&fonts, &spec, &planner.policy.limits);
                    let max_height = measurer
                        .measure(node, FragmentSlice::Whole, region, frame, maximum, 0)
                        .unwrap()
                        .height;
                    let fitted = planner
                        .fit_group(
                            group,
                            &FitTarget {
                                pattern: Pattern::Stack,
                                region,
                                frames: &[frame],
                                lane: 0,
                                y: frame.y,
                                relations: &[],
                                tables_on_page: &BTreeSet::new(),
                                center_single_statement: false,
                            },
                            &mut measurer,
                        )
                        .unwrap();
                    let Some(fitted) = fitted else {
                        break;
                    };
                    let size = fitted.placements[0].font_size;
                    assert!(size <= previous, "{purpose:?} width={width} count={count}");
                    previous = size;
                    if max_height <= frame.height {
                        assert_eq!(
                            size, maximum,
                            "fitting content must retain preferred maximum"
                        );
                    } else {
                        saw_overflow = true;
                        assert!(size < maximum);
                        let next = size + planner.policy.font_step;
                        let next_height = measurer
                            .measure(node, FragmentSlice::Whole, region, frame, next, 0)
                            .unwrap()
                            .height;
                        assert!(
                            next_height > frame.height,
                            "next larger step also fits: {purpose:?}, {count}, {size}"
                        );
                    }
                    assert!(fitted.bottom <= frame.y + frame.height);
                }
                assert!(
                    saw_overflow,
                    "must cross actual overflow for {purpose:?}, width={width}"
                );
            }
        }
    }

    #[test]
    fn full_planner_keeps_preferred_until_first_physical_overflow() {
        for purpose in [
            PresentationPurpose::Conference,
            PresentationPurpose::Seminar,
            PresentationPurpose::Handout,
        ] {
            let mut template = template(2_000_000);
            template.regions[1].margins = wasmppt_deck::TextMargins::default();
            template.regions[1].generation_frame = Some(template.regions[1].frame);
            let region = &template.regions[1];
            let maximum = purpose.typography().1 + 400;
            let planner = DeckPlanner::default();
            let fonts = FontCatalog::default();
            let mut previous = maximum;
            let mut crossed_overflow = false;
            for count in 1..=20 {
                let mut list = list_node(4, count);
                // One indivisible authored block fixes this physical one-column topology.
                list.split = SplitPolicy::Never;
                let mut spec = spec(vec![list]);
                spec.layout.presentation = purpose;
                let plan = planner.plan(&spec, &template, &fonts, &limits()).unwrap();
                if !plan.failed_slides.is_empty() {
                    assert!(plan.pages.is_empty());
                    assert!(
                        plan.diagnostics.iter().any(|diagnostic| diagnostic.code
                            == DeckDiagnosticCode::PLAN_ATOMIC_OVERFLOW)
                    );
                    break;
                }
                assert_eq!(plan.pages.len(), 1);
                assert_eq!(plan.pages[0].topology.kind, LayoutTopology::Stack);
                let fragment = fragments(&plan.pages[0]).next().unwrap();
                let size = fragment.type_choice.font_size;
                assert!(size <= previous);
                previous = size;
                let node = &spec.logical_slides[0].nodes[0];
                let mut measurer = Measurer::new(&fonts, &spec, &planner.policy.limits);
                let at = |font, measurer: &mut Measurer<'_>| {
                    measurer
                        .measure(node, fragment.slice, region, region.frame, font, 0)
                        .unwrap()
                        .height
                };
                if at(maximum, &mut measurer) <= region.frame.height {
                    assert_eq!(
                        size, maximum,
                        "full planner prematurely shrank {purpose:?} count={count}"
                    );
                } else {
                    crossed_overflow = true;
                    assert!(size < maximum);
                    assert!(
                        at(size + planner.policy.font_step, &mut measurer) > region.frame.height
                    );
                }
                assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
            }
            assert!(
                crossed_overflow,
                "full planner must exercise the first overflow for {purpose:?}"
            );
        }
    }

    #[test]
    fn planning_is_deterministic_and_preserves_exact_source_coverage() {
        let spec = spec(vec![
            text_node(
                3,
                SemanticRole::Title,
                SplitPolicy::Never,
                "A stable heading",
            ),
            text_node(
                4,
                SemanticRole::Prose,
                SplitPolicy::Text,
                "First sentence. Second sentence. Third sentence. Fourth sentence.",
            ),
            code_node(5, "one\ntwo\nthree\nfour\n"),
        ]);
        let template = template(850_000);
        let planner = DeckPlanner::default();
        let first = planner
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        let second = planner
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();

        assert_eq!(first, second);
        assert!(validate_deck_plan(&spec, &template, &first, &limits()).is_valid());
        assert!(first.pages.len() > 1);
        assert_eq!(
            first.pages[1].continuation.repeated_heading_node_id,
            Some(id(3))
        );
        assert_eq!(
            first.pages[1].continuation.label,
            Some(format!("2/{}", first.pages.len()))
        );
        assert!(first.pages.iter().flat_map(fragments).all(|fragment| {
            fragment.type_choice.font_size == 0 || fragment.type_choice.font_size >= 1_400
        }));
        assert!(
            first
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == DeckDiagnosticCode::PLAN_FONT_RISK)
        );
    }

    #[test]
    fn a_long_titled_list_continues_across_pages_without_plan_drift() {
        let source = range(40);
        let list = SemanticNode {
            id: id(4),
            source: source.clone(),
            role: SemanticRole::List,
            split: SplitPolicy::ListItems,
            content: SemanticContent::List(ListContent {
                ordered: false,
                start: 1,
                items: (0..24u8)
                    .map(|item| ListItem {
                        id: id(100 + item),
                        source: source.clone(),
                        blocks: vec![SemanticNode {
                            id: id(150 + item),
                            source: source.clone(),
                            role: SemanticRole::Prose,
                            split: SplitPolicy::Never,
                            content: SemanticContent::Text(RichText {
                                runs: vec![RichTextRun {
math: None,
                                    text: format!(
                                        "Finding {}: the measured result stayed within the expected operating range.",
                                        item + 1
                                    ),
                                    marks: TextMarks::default(),
                                    hyperlink: None,
                                }],
                            }),
                        }],
                        children: vec![],
                    })
                    .collect(),
            }),
        };
        let mut spec = spec(vec![
            text_node(
                3,
                SemanticRole::Title,
                SplitPolicy::Never,
                "Automatic pagination",
            ),
            list,
        ]);
        // A Markdown deck opens with an H1, so its first slide is a title slide.
        spec.logical_slides[0].kind = LogicalSlideKind::Title;
        let template = cover_and_content_template(850_000);

        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        let report = validate_deck_plan(&spec, &template, &plan, &limits());

        assert!(report.is_valid(), "{:?}", report.diagnostics);
        assert!(plan.pages.len() > 1);
        let content = template.layouts[0].id;
        assert!(
            plan.pages
                .iter()
                .all(|page| page.template_layout_id == content)
        );
    }

    #[test]
    fn cover_details_follow_the_heading_into_the_content_body() {
        let template = cover_and_content_template(3_000_000);
        for block in [
            code_node(5, "Hello\nthere"),
            text_node(5, SemanticRole::Section, SplitPolicy::Never, "Section"),
        ] {
            let mut input = spec(vec![
                text_node(3, SemanticRole::Title, SplitPolicy::Never, "Title"),
                text_node(4, SemanticRole::Subtitle, SplitPolicy::Text, "Author"),
                block,
            ]);
            input.logical_slides[0].kind = LogicalSlideKind::Title;
            let plan = DeckPlanner::default()
                .plan(&input, &template, &FontCatalog::default(), &limits())
                .unwrap();
            assert_eq!(plan.pages.len(), 1);
            assert_eq!(plan.pages[0].template_layout_id, template.layouts[0].id);
            assert!(validate_deck_plan(&input, &template, &plan, &limits()).is_valid());
        }
    }

    #[test]
    fn incompatible_middle_slide_is_isolated_on_full_and_incremental_plans() {
        let mut input = spec(vec![text_node(
            3,
            SemanticRole::Title,
            SplitPolicy::Never,
            "First",
        )]);
        input.logical_slides[0].kind = LogicalSlideKind::Title;
        for key in [8, 10] {
            let mut slide = input.logical_slides[0].clone();
            slide.id = id(key);
            slide.nodes[0].id = id(key + 1);
            input.logical_slides.push(slide);
        }
        let template = title_template(2_500_000);
        let planner = DeckPlanner::default();
        let fonts = FontCatalog::default();
        let plan = |spec: &DeckSpec| planner.plan(spec, &template, &fonts, &limits()).unwrap();
        let ready = plan(&input);
        for missing_layout in [false, true] {
            let mut edited = input.clone();
            if missing_layout {
                edited.logical_slides[1].kind = LogicalSlideKind::Content;
            } else {
                edited.logical_slides[1]
                    .nodes
                    .push(code_node(12, "Hello\nthere"));
            }
            let partial = plan(&edited);
            assert_eq!(partial.failed_slides, [id(8)]);
            assert_eq!(
                partial.pages,
                [ready.pages[0].clone(), ready.pages[2].clone()]
            );
            assert!(
                partial
                    .diagnostics
                    .iter()
                    .any(|d| d.code == DeckDiagnosticCode::PLAN_MISSING_LAYOUT
                        && d.node_id == Some(id(if missing_layout { 8 } else { 12 })))
            );
            let update = planner
                .replan(&input, &ready, &edited, &template, &fonts, &limits())
                .unwrap();
            assert_eq!(update.plan, partial);
            let repaired = planner
                .replan(&edited, &partial, &input, &template, &fonts, &limits())
                .unwrap();
            assert_eq!(repaired.plan, ready);
        }
        let mut invalid = template;
        invalid.layouts.clear();
        assert!(planner.plan(&input, &invalid, &fonts, &limits()).is_err());
    }

    #[test]
    fn a_title_slide_with_only_cover_details_keeps_the_cover_layout() {
        let mut spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Title"),
            text_node(4, SemanticRole::Subtitle, SplitPolicy::Text, "Alan Kang"),
        ]);
        spec.logical_slides[0].kind = LogicalSlideKind::Title;
        let template = cover_and_content_template(850_000);

        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();

        assert_eq!(plan.pages.len(), 1);
        assert_eq!(plan.pages[0].template_layout_id, id(130));
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn title_details_share_one_non_overlapping_cover_flow() {
        let mut spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Title"),
            text_node(4, SemanticRole::Subtitle, SplitPolicy::Text, "Alan Kang"),
            text_node(5, SemanticRole::Prose, SplitPolicy::Text, "2025-08-01"),
        ]);
        spec.logical_slides[0].kind = LogicalSlideKind::Title;
        let template = title_template(2_500_000);

        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        let details = fragments(&plan.pages[0])
            .filter(|fragment| {
                matches!(fragment.source_node_id, value if value == id(4) || value == id(5))
            })
            .collect::<Vec<_>>();

        assert_eq!(details.len(), 2);
        assert!(details[0].frame.y.saturating_add(details[0].frame.height) <= details[1].frame.y);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn titled_display_math_keeps_the_content_layout_and_heading() {
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Result"),
            SemanticNode {
                id: id(4),
                source: range(40),
                role: SemanticRole::DisplayMath,
                split: SplitPolicy::Never,
                content: SemanticContent::Svg(wasmppt_deck::SvgContent {
                    resource_id: id(90),
                    fallback_resource_id: None,
                    source_text: Some("y=mx+b".to_owned()),
                }),
            },
        ]);
        let mut spec = spec;
        spec.resources.push(DeckResource {
            id: id(90),
            kind: ResourceKind::Svg,
            media_type: "image/svg+xml".to_owned(),
            bytes: br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#.to_vec().into(),
            intrinsic_size: Some(PixelSize {
                width: 100,
                height: 20,
            }),
        });
        spec.logical_slides[0].nodes.insert(
            1,
            text_node(
                5,
                SemanticRole::Prose,
                SplitPolicy::Text,
                "Before the equation.",
            ),
        );
        spec.logical_slides[0].nodes.push(text_node(
            6,
            SemanticRole::Prose,
            SplitPolicy::Text,
            "After the equation.",
        ));
        let mut template = template_with_statement(5_500_000);
        let body = template
            .regions
            .iter_mut()
            .find(|region| region.role == RegionRole::Body)
            .unwrap();
        body.generation_style.math_alignment = Some(wasmppt_deck::HorizontalAlignment::Start);
        body.generation_style.math_gap = Some(228_600);
        let safe = body.frame;
        let body_id = body.id;
        body.bleed_frame = Some(EmuRect {
            x: 100_000,
            y: 1_000_000,
            width: 9_800_000,
            height: 6_000_000,
        });

        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();

        assert_eq!(plan.pages[0].template_layout_id, id(100));
        assert_eq!(plan.pages[0].regions[0].fragments[0].source_node_id, id(3));
        let formula = fragments(&plan.pages[0])
            .find(|fragment| fragment.source_node_id == id(4))
            .unwrap();
        assert_eq!(formula.frame.x, safe.x + template.regions[1].margins.left);
        let before = fragments(&plan.pages[0])
            .find(|f| f.source_node_id == id(5))
            .unwrap();
        let after = fragments(&plan.pages[0])
            .find(|f| f.source_node_id == id(6))
            .unwrap();
        assert!(formula.frame.y - before.frame.y - before.frame.height >= 228_600);
        assert!(after.frame.y - formula.frame.y - formula.frame.height >= 228_600);
        assert!(
            formula.frame.width <= 3_000_000,
            "formula filled its lane: {formula:?}"
        );
        assert!(
            formula.frame.height <= 700_000,
            "formula became media-sized: {formula:?}"
        );
        assert!(
            plan.pages[0]
                .regions
                .iter()
                .filter(|region| region.template_region_id == body_id)
                .all(|region| region.frame.is_within(safe))
        );
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn inline_math_children_use_their_natural_inline_width_in_source_order() {
        let inline = SemanticNode {
            id: id(4),
            source: SourceRange::new("deck.md", 40, 80),
            role: SemanticRole::Prose,
            split: SplitPolicy::Children,
            content: SemanticContent::Children(vec![
                text_node(5, SemanticRole::Prose, SplitPolicy::Text, "A "),
                SemanticNode {
                    id: id(6),
                    source: range(42),
                    role: SemanticRole::Prose,
                    split: SplitPolicy::Never,
                    content: SemanticContent::Svg(wasmppt_deck::SvgContent {
                        resource_id: id(90),
                        fallback_resource_id: None,
                        source_text: Some("$E=mc^2$".to_owned()),
                    }),
                },
                text_node(
                    7,
                    SemanticRole::Prose,
                    SplitPolicy::Never,
                    "\nremains inline.",
                ),
            ]),
        };
        let mut spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Model"),
            inline,
        ]);
        spec.resources.push(DeckResource {
            id: id(90),
            kind: ResourceKind::Svg,
            media_type: "image/svg+xml".to_owned(),
            bytes: br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#.to_vec().into(),
            intrinsic_size: Some(PixelSize {
                width: 64,
                height: 24,
            }),
        });

        let plan = DeckPlanner::default()
            .plan(
                &spec,
                &template(500_000),
                &FontCatalog::default(),
                &limits(),
            )
            .unwrap();
        let parts = [id(5), id(6), id(7)].map(|node| {
            fragments(&plan.pages[0])
                .find(|fragment| fragment.source_node_id == node)
                .unwrap()
                .frame
        });

        assert!(parts.windows(2).all(|pair| pair[0].x < pair[1].x));
        assert!(
            parts[2].x > parts[1].x.saturating_add(parts[1].width),
            "the authored space after inline math must be physical layout space: {parts:?}"
        );
        let leading = fragments(&plan.pages[0])
            .find(|fragment| fragment.source_node_id == id(5))
            .unwrap();
        assert!(
            leading.frame.width < text_line_height(leading.type_choice.font_size) * 2,
            "a short inline word inherited the block-flow minimum width: {leading:?}"
        );
        assert!(parts.windows(2).all(|pair| {
            pair[0].y.abs_diff(pair[1].y)
                <= u64::try_from(pair[0].height.max(pair[1].height)).unwrap_or(u64::MAX)
        }));
        assert!(validate_deck_plan(&spec, &template(500_000), &plan, &limits()).is_valid());

        // A host's real advances must own the formula's horizontal position, rather than
        // accumulating the deterministic character estimate along Latin or Korean prefixes.
        for prefix in ["Longer English prefix ", "한글로 길게 작성한 문장 "] {
            let SemanticContent::Children(children) = &mut spec.logical_slides[0].nodes[1].content
            else {
                unreachable!();
            };
            let SemanticContent::Text(text) = &mut children[0].content else {
                unreachable!();
            };
            text.runs[0].text = prefix.to_owned();
            let measure = |text: &str, style: InlineTextStyle<'_>| {
                Some(text.chars().count() as i64 * i64::from(style.font_size) * 20)
            };
            let measured = DeckPlanner::default()
                .plan_with_inline_measurer(
                    &spec,
                    &template(500_000),
                    &FontCatalog::default(),
                    &limits(),
                    Some(&measure),
                )
                .unwrap();
            let first = fragments(&measured.pages[0])
                .find(|fragment| fragment.source_node_id == id(5))
                .unwrap();
            let formula = fragments(&measured.pages[0])
                .find(|fragment| fragment.source_node_id == id(6))
                .unwrap();
            assert_eq!(
                formula.frame.x - first.frame.x,
                prefix.chars().count() as i64 * i64::from(first.type_choice.font_size) * 20
            );
            let repeated = DeckPlanner::default()
                .plan_with_inline_measurer(
                    &spec,
                    &template(500_000),
                    &FontCatalog::default(),
                    &limits(),
                    Some(&measure),
                )
                .unwrap();
            assert_eq!(measured, repeated);
            let other = DeckPlanner::default()
                .plan_with_inline_measurer(
                    &spec,
                    &template(500_000),
                    &FontCatalog::default(),
                    &limits(),
                    Some(&|text, style| measure(text, style).map(|width| width + 1)),
                )
                .unwrap();
            assert_ne!(
                measured.id, other.id,
                "host advance changes invalidate plan identity"
            );
        }
    }

    #[test]
    fn inline_formula_in_list_keeps_native_marker_beside_formula() {
        let source = SourceRange::new("deck.md", 40, 90);
        let marker_source = SourceRange::new("deck.md", 40, 42);
        let mut last = text_node(
            9,
            SemanticRole::Prose,
            SplitPolicy::Never,
            " : positive constant",
        );
        last.source = SourceRange::new("deck.md", 45, 70);
        let marker = SemanticNode {
            id: id(5),
            source: marker_source.clone(),
            role: SemanticRole::List,
            split: SplitPolicy::ListItems,
            content: SemanticContent::List(ListContent {
                ordered: false,
                start: 1,
                items: vec![ListItem {
                    id: id(6),
                    source: marker_source,
                    blocks: vec![],
                    children: vec![],
                }],
            }),
        };
        let formula = SemanticNode {
            id: id(7),
            source: SourceRange::new("deck.md", 42, 70),
            role: SemanticRole::Prose,
            split: SplitPolicy::Children,
            content: SemanticContent::Children(vec![
                SemanticNode {
                    id: id(10),
                    source: SourceRange::new("deck.md", 42, 45),
                    role: SemanticRole::Prose,
                    split: SplitPolicy::Never,
                    content: SemanticContent::Svg(wasmppt_deck::SvgContent {
                        resource_id: id(90),
                        fallback_resource_id: None,
                        source_text: Some("$c$".to_owned()),
                    }),
                },
                last,
            ]),
        };
        let item = SemanticNode {
            id: id(4),
            source,
            role: SemanticRole::List,
            split: SplitPolicy::Children,
            content: SemanticContent::Children(vec![marker, formula]),
        };
        let mut spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Constants"),
            item,
        ]);
        spec.resources.push(DeckResource {
            id: id(90),
            kind: ResourceKind::Svg,
            media_type: "image/svg+xml".to_owned(),
            bytes: br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#.to_vec().into(),
            intrinsic_size: Some(PixelSize {
                width: 24,
                height: 24,
            }),
        });
        let template = template(500_000);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        let parts = [id(5), id(10), id(9)].map(|node| {
            fragments(&plan.pages[0])
                .find(|fragment| fragment.source_node_id == node)
                .unwrap()
                .frame
        });
        assert!(parts.windows(2).all(|pair| pair[0].x < pair[1].x));
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn nested_section_headings_flow_through_the_content_body() {
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Comparison"),
            text_node(4, SemanticRole::Section, SplitPolicy::Never, "Control"),
            text_node(
                5,
                SemanticRole::Prose,
                SplitPolicy::Text,
                "Stable baseline.",
            ),
            text_node(6, SemanticRole::Section, SplitPolicy::Never, "Treatment"),
            text_node(
                7,
                SemanticRole::Prose,
                SplitPolicy::Text,
                "Measured improvement.",
            ),
        ]);
        let template = template(5_500_000);

        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();

        assert_eq!(plan.pages[0].regions[0].fragments[0].source_node_id, id(3));
        assert!(fragments(&plan.pages[0]).any(|fragment| fragment.source_node_id == id(4)));
        assert!(fragments(&plan.pages[0]).any(|fragment| fragment.source_node_id == id(6)));
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn peer_sections_are_assigned_to_distinct_topology_slots() {
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Comparison"),
            text_node(4, SemanticRole::Section, SplitPolicy::Never, "Control"),
            text_node(
                5,
                SemanticRole::Prose,
                SplitPolicy::Text,
                "Stable baseline.",
            ),
            text_node(6, SemanticRole::Section, SplitPolicy::Never, "Treatment"),
            text_node(
                7,
                SemanticRole::Prose,
                SplitPolicy::Text,
                "Measured improvement.",
            ),
        ]);

        let plan = DeckPlanner::default()
            .plan(
                &spec,
                &template(5_500_000),
                &FontCatalog::default(),
                &limits(),
            )
            .unwrap();
        let slots = [id(4), id(6)]
            .into_iter()
            .map(|node_id| {
                plan.pages[0]
                    .regions
                    .iter()
                    .find(|region| {
                        region
                            .fragments
                            .iter()
                            .any(|fragment| fragment.source_node_id == node_id)
                    })
                    .map(|region| match region.placement {
                        RegionPlacement::Slot(slot) => slot,
                        RegionPlacement::Fixed => u16::MAX,
                    })
                    .unwrap()
            })
            .collect::<BTreeSet<_>>();

        assert_eq!(slots.len(), 2);
        assert_ne!(plan.pages[0].topology.kind, LayoutTopology::Stack);
        assert!(validate_deck_plan(&spec, &template(5_500_000), &plan, &limits()).is_valid());
    }

    #[test]
    fn prose_and_display_equations_retain_source_reading_order() {
        let equation = |identity| SemanticNode {
            id: id(identity),
            source: range(u32::from(identity) * 10),
            role: SemanticRole::DisplayMath,
            split: SplitPolicy::Never,
            content: SemanticContent::Svg(wasmppt_deck::SvgContent {
                resource_id: id(90),
                fallback_resource_id: None,
                source_text: Some("x=(A^TA)^{-1}A^Tb".to_owned()),
            }),
        };
        let spec = spec_with_resources(
            vec![
                text_node(
                    3,
                    SemanticRole::Title,
                    SplitPolicy::Never,
                    "Least squares is a projection",
                ),
                text_node(
                    4,
                    SemanticRole::Prose,
                    SplitPolicy::Text,
                    "For noisy data, solve",
                ),
                equation(5),
                text_node(
                    6,
                    SemanticRole::Prose,
                    SplitPolicy::Text,
                    "The residual is orthogonal to the column space, so",
                ),
                equation(7),
            ],
            vec![DeckResource {
                id: id(90),
                kind: ResourceKind::Svg,
                media_type: "image/svg+xml".to_owned(),
                bytes: br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#.to_vec().into(),
                intrinsic_size: Some(PixelSize {
                    width: 240,
                    height: 36,
                }),
            }],
        );
        let template = template(5_500_000);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert_eq!(plan.pages.len(), 1);
        let places = [4, 5, 6, 7].map(|node| {
            let region = plan.pages[0]
                .regions
                .iter()
                .find(|region| {
                    region
                        .fragments
                        .iter()
                        .any(|f| f.source_node_id == id(node))
                })
                .unwrap();
            let fragment = region
                .fragments
                .iter()
                .find(|f| f.source_node_id == id(node))
                .unwrap();
            (
                match region.placement {
                    RegionPlacement::Fixed => 0,
                    RegionPlacement::Slot(slot) => slot,
                },
                fragment.frame.y,
            )
        });
        assert!(
            places.windows(2).all(|pair| pair[0] <= pair[1]),
            "Equation/prose reading order changed: {places:?}"
        );
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn media_text_source_orders_evaluate_both_mirrored_assignments() {
        let prose = text_node(4, SemanticRole::Prose, SplitPolicy::Text, "Explanation");
        let figure = figure_node(5, 90, "diagram");
        for nodes in [
            vec![prose.clone(), figure.clone()],
            vec![figure.clone(), prose.clone()],
        ] {
            let units = build_flow(&nodes, &[], 16).unwrap();
            let groups = group_units(&units);
            let start = Pattern::MediaStart.assignments(&groups, 2, None);
            let end = Pattern::MediaEnd.assignments(&groups, 2, None);

            assert_eq!(start.len(), 1);
            assert_eq!(end.len(), 1);
            for (index, group) in groups.iter().enumerate() {
                assert_eq!(start[0][index] == 0, group.is_media());
                assert_eq!(end[0][index] == 1, group.is_media());
            }
        }
    }

    #[test]
    fn gallery_frames_follow_portrait_and_wide_aspects_without_unsafe_crop() {
        for (aspects, horizontal) in [
            (vec![(600, 1_000), (600, 1_000)], true),
            (vec![(2_000, 600), (2_000, 600)], false),
        ] {
            let spec = gallery_spec(&aspects);
            let plan = DeckPlanner::default()
                .plan(
                    &spec,
                    &template(5_500_000),
                    &FontCatalog::default(),
                    &limits(),
                )
                .unwrap();
            let media = fragments(&plan.pages[0])
                .filter(|fragment| fragment.media.is_some())
                .collect::<Vec<_>>();

            assert_eq!(plan.pages[0].topology.kind, LayoutTopology::Gallery);
            assert_eq!(media.len(), 2);
            assert!(media.iter().all(|fragment| {
                let placement = fragment.media.unwrap();
                placement.fit != ContentFit::Cover
                    || cover_crop_penalty(placement.source_size, placement.slot)
                        <= u64::from(PlannerPolicy::default().max_cover_crop_per_mille)
            }));
            if horizontal {
                assert_eq!(media[0].frame.y, media[1].frame.y);
                assert_ne!(media[0].frame.x, media[1].frame.x);
            } else {
                assert_eq!(media[0].frame.x, media[1].frame.x);
                assert_ne!(media[0].frame.y, media[1].frame.y);
            }
            assert!(validate_deck_plan(&spec, &template(5_500_000), &plan, &limits()).is_valid());
        }
    }

    #[test]
    fn ordinary_related_prose_can_continue_after_a_media_only_bleed_page() {
        let spec = single_media_spec(
            (100, 400),
            Some("Ordinary related prose may continue on the next page."),
        );
        let mut template = template(4_500_000);
        template.regions[1].margins = TextMargins {
            left: 100_000,
            right: 100_000,
            top: 100_000,
            bottom: 100_000,
        };
        template.regions[1].bleed_frame = Some(EmuRect {
            height: 4_800_600,
            ..template.regions[1].frame
        });
        let planner = DeckPlanner::default();
        let fonts = FontCatalog::default();
        let (plan, metrics) = planner
            .plan_with_metrics(&spec, &template, &fonts, &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty(), "{:?}", plan.diagnostics);
        assert_eq!(plan.pages.len(), 2);
        assert_ne!(page_containing(&plan, id(4)), page_containing(&plan, id(5)));
        assert!(fragments(&plan.pages[0]).any(|fragment| fragment.source_node_id == id(4)));
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
        assert!(
            metrics.candidate_assignments <= PlannerLimits::default().max_candidate_assignments
        );
        assert!(metrics.measurements <= PlannerLimits::default().max_measurements);

        // The fallback cannot reset its assignment allowance after the cohesive pass.
        let mut bounded = PlannerPolicy::default();
        bounded.limits.max_candidate_assignments = metrics.candidate_assignments - 1;
        let failure = DeckPlanner::new(bounded)
            .plan(&spec, &template, &fonts, &limits())
            .unwrap_err();
        assert_eq!(failure.code, DeckDiagnosticCode::PLAN_WORK_LIMIT);

        let mut captioned = spec.clone();
        captioned.logical_slides[0].nodes[2].role = SemanticRole::Caption;
        captioned.logical_slides[0].nodes[2].split = SplitPolicy::Never;
        captioned.logical_slides[0].media_text_relations[0].explicit_caption = true;
        let rejected = planner
            .plan(&captioned, &template, &fonts, &limits())
            .unwrap();
        assert_eq!(rejected.failed_slides, [captioned.logical_slides[0].id]);
        assert!(rejected.pages.is_empty());
    }

    #[test]
    fn pure_media_bleed_does_not_inherit_text_insets_at_the_readable_floor() {
        let spec = single_media_spec((1_000, 4_000), None);
        let mut template = template(4_600_000);
        let bleed = EmuRect {
            x: 100_000,
            y: 1_000_000,
            width: 9_800_000,
            height: 4_800_600,
        };
        template.regions[1].bleed_frame = Some(bleed);
        template.regions[1].margins.top = 100_000;
        template.regions[1].margins.bottom = 100_000;
        let authored = template.clone();
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty());
        let media = fragments(&plan.pages[0])
            .find_map(|fragment| fragment.media)
            .unwrap();
        assert_eq!(media.fit, ContentFit::Contain);
        assert_eq!(media.slot, bleed);
        assert_eq!(media.visible_frame.height, bleed.height);
        assert!(media.visible_frame.width >= PlannerPolicy::default().readable_media_floor);
        assert_eq!(template, authored);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn media_only_content_uses_bleed_but_mixed_content_stays_in_the_safe_envelope() {
        let mut template = template(5_500_000);
        let safe = template.regions[1].frame;
        let bleed = EmuRect {
            x: 100_000,
            y: 1_000_000,
            width: 9_800_000,
            height: 6_000_000,
        };
        template.regions[1].bleed_frame = Some(bleed);
        // Bundled POTX profiles also declare text generation bounds. These must
        // not mask the wider, independently authorized media-only area.
        template.regions[1].generation_frame = Some(safe);
        let body_id = template.regions[1].id;

        let media_plan = DeckPlanner::default()
            .plan(
                &gallery_spec(&[(1_600, 900), (900, 1_600)]),
                &template,
                &FontCatalog::default(),
                &limits(),
            )
            .unwrap();
        let media_regions = media_plan.pages[0]
            .regions
            .iter()
            .filter(|region| region.template_region_id == body_id)
            .collect::<Vec<_>>();
        assert!(
            media_regions
                .iter()
                .all(|region| region.frame.is_within(bleed))
        );
        assert!(
            media_regions
                .iter()
                .any(|region| !region.frame.is_within(safe))
        );

        let mixed_spec = single_media_spec(
            (1_600, 900),
            Some("A related paragraph keeps image and copy inside the conservative safe area."),
        );
        let mixed_plan = DeckPlanner::default()
            .plan(&mixed_spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(
            mixed_plan.pages[0]
                .regions
                .iter()
                .filter(|region| region.template_region_id == body_id)
                .all(|region| region.frame.is_within(safe))
        );
        assert!(validate_deck_plan(&mixed_spec, &template, &mixed_plan, &limits()).is_valid());
    }

    #[test]
    fn gallery_captions_stay_with_their_figures_without_overlap() {
        let mut spec = gallery_spec(&[(1_600, 900), (900, 1_600)]);
        let SemanticContent::Children(children) = &mut spec.logical_slides[0].nodes[1].content
        else {
            unreachable!();
        };
        for index in (0..2usize).rev() {
            let mut caption = text_node(
                20 + u8::try_from(index).unwrap(),
                SemanticRole::Caption,
                SplitPolicy::Text,
                &format!("Caption {index}"),
            );
            caption.source = SourceRange::new(
                "deck.md",
                415 + u32::try_from(index).unwrap() * 20,
                419 + u32::try_from(index).unwrap() * 20,
            );
            children[index].source = SourceRange::new(
                "deck.md",
                410 + u32::try_from(index).unwrap() * 20,
                414 + u32::try_from(index).unwrap() * 20,
            );
            children.insert(index + 1, caption);
        }
        let mut template = template(5_500_000);
        let safe = template.regions[1].frame;
        template.regions[1].bleed_frame = Some(EmuRect {
            x: 100_000,
            y: 1_000_000,
            width: 9_800_000,
            height: 6_000_000,
        });
        let body_id = template.regions[1].id;
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();

        for (figure, caption) in [(id(10), id(20)), (id(11), id(21))] {
            let figure_region = plan.pages[0]
                .regions
                .iter()
                .find(|region| {
                    region
                        .fragments
                        .iter()
                        .any(|fragment| fragment.source_node_id == figure)
                })
                .unwrap();
            let caption_region = plan.pages[0]
                .regions
                .iter()
                .find(|region| {
                    region
                        .fragments
                        .iter()
                        .any(|fragment| fragment.source_node_id == caption)
                })
                .unwrap();
            assert_eq!(figure_region.placement, caption_region.placement);
            assert!(
                figure_region
                    .frame
                    .y
                    .saturating_add(figure_region.frame.height)
                    <= caption_region.frame.y,
                "figure {:?} at {:?} overlaps caption {:?} at {:?}",
                figure,
                figure_region.frame,
                caption,
                caption_region.frame
            );
        }
        assert!(
            plan.pages[0]
                .regions
                .iter()
                .filter(|region| region.template_region_id == body_id)
                .all(|region| region.frame.is_within(safe))
        );
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn ten_mixed_gallery_captions_paginate_with_their_figures() {
        let aspects = [
            (2_400, 600),
            (600, 1_600),
            (1_000, 1_000),
            (1_800, 900),
            (800, 1_400),
            (2_000, 700),
            (700, 1_500),
            (1_100, 1_000),
            (1_600, 900),
            (900, 1_600),
        ];
        let mut spec = gallery_spec(&aspects);
        {
            let SemanticContent::Children(children) = &mut spec.logical_slides[0].nodes[1].content
            else {
                unreachable!();
            };
            for index in (0..aspects.len()).rev() {
                let identity = u8::try_from(index).unwrap();
                let mut caption = text_node(
                    30 + identity,
                    SemanticRole::Caption,
                    SplitPolicy::Text,
                    &format!("Caption {index}"),
                );
                caption.source = SourceRange::new(
                    "deck.md",
                    419 + u32::try_from(index).unwrap() * 10,
                    420 + u32::try_from(index).unwrap() * 10,
                );
                children.insert(index + 1, caption);
            }
        }
        spec.logical_slides[0].media_text_relations = (0..aspects.len())
            .map(|index| {
                let identity = u8::try_from(index).unwrap();
                MediaTextRelation {
                    media_node_id: id(10 + identity),
                    text_node_id: id(30 + identity),
                    proximity: MediaTextProximity::AdjacentBlocks,
                    text_side: MediaTextSide::AfterMedia,
                    explicit_caption: true,
                }
            })
            .collect();
        let plan = DeckPlanner::default()
            .plan(
                &spec,
                &template(5_500_000),
                &FontCatalog::default(),
                &limits(),
            )
            .unwrap();

        assert!(plan.pages.len() >= 2);
        for index in 0..aspects.len() {
            let identity = u8::try_from(index).unwrap();
            let figure = id(10 + identity);
            let caption = id(30 + identity);
            let page_id = page_containing(&plan, figure);
            assert_eq!(page_id, page_containing(&plan, caption));
            let page = plan.pages.iter().find(|page| page.id == page_id).unwrap();
            let placement = |node| {
                page.regions
                    .iter()
                    .find(|region| {
                        region
                            .fragments
                            .iter()
                            .any(|fragment| fragment.source_node_id == node)
                    })
                    .unwrap()
                    .placement
            };
            assert_eq!(placement(figure), placement(caption));
        }
        assert!(validate_deck_plan(&spec, &template(5_500_000), &plan, &limits()).is_valid());
    }

    #[test]
    fn ten_mixed_gallery_items_with_sparse_captions_balance_across_pages() {
        let aspects = [
            (1_000, 1_000),
            (1_000, 1_000),
            (500, 1_000),
            (2_667, 1_000),
            (1_000, 1_000),
            (1_000, 1_000),
            (500, 1_000),
            (2_667, 1_000),
            (1_000, 1_000),
            (1_000, 1_000),
        ];
        let mut spec = gallery_spec(&aspects);
        let SemanticContent::Children(children) = &mut spec.logical_slides[0].nodes[1].content
        else {
            unreachable!();
        };
        for index in [7usize, 2] {
            let identity = u8::try_from(index).unwrap();
            let mut caption = text_node(
                40 + identity,
                SemanticRole::Caption,
                SplitPolicy::Never,
                &format!("Caption {index}"),
            );
            caption.source = SourceRange::new(
                "deck.md",
                419 + u32::try_from(index).unwrap() * 10,
                420 + u32::try_from(index).unwrap() * 10,
            );
            children.insert(index + 1, caption);
        }
        let plan = DeckPlanner::default()
            .plan(
                &spec,
                &template(5_500_000),
                &FontCatalog::default(),
                &limits(),
            )
            .unwrap();
        let loads = plan
            .pages
            .iter()
            .map(|page| {
                fragments(page)
                    .filter(|fragment| fragment.media.is_some())
                    .count()
            })
            .collect::<Vec<_>>();

        assert_eq!(loads.iter().sum::<usize>(), 10);
        assert!(loads.len() <= 3);
        assert!(loads.iter().max().unwrap() - loads.iter().min().unwrap() <= 1);
        assert!(validate_deck_plan(&spec, &template(5_500_000), &plan, &limits()).is_valid());
    }

    #[test]
    fn galleries_from_two_to_ten_items_use_balanced_bounded_pages() {
        for item_count in 2usize..=10 {
            let spec = gallery_spec(&vec![(1_000, 1_000); item_count]);
            let plan = DeckPlanner::default()
                .plan(
                    &spec,
                    &template(5_500_000),
                    &FontCatalog::default(),
                    &limits(),
                )
                .unwrap();
            let loads = plan
                .pages
                .iter()
                .map(|page| {
                    assert_eq!(page.topology.kind, LayoutTopology::Gallery);
                    fragments(page)
                        .filter(|fragment| fragment.media.is_some())
                        .count()
                })
                .collect::<Vec<_>>();

            assert_eq!(loads.iter().sum::<usize>(), item_count);
            assert!(loads.iter().all(|load| (2..=6).contains(load)));
            assert!(
                loads.iter().max().unwrap() - loads.iter().min().unwrap() <= 1,
                "items={item_count}, loads={loads:?}"
            );
            assert!(validate_deck_plan(&spec, &template(5_500_000), &plan, &limits()).is_valid());
        }
    }

    #[test]
    fn mixed_aspect_gallery_uses_bounded_crop_and_non_uniform_tracks() {
        let spec = gallery_spec(&[
            (2_400, 600),
            (600, 1_600),
            (1_000, 1_000),
            (1_800, 900),
            (800, 1_400),
        ]);
        let plan = DeckPlanner::default()
            .plan(
                &spec,
                &template(5_500_000),
                &FontCatalog::default(),
                &limits(),
            )
            .unwrap();
        let placements = plan
            .pages
            .iter()
            .flat_map(fragments)
            .filter_map(|fragment| fragment.media)
            .collect::<Vec<_>>();

        assert_eq!(placements.len(), 5);
        assert!(placements.iter().all(|placement| {
            placement.fit != ContentFit::Cover
                || cover_crop_penalty(placement.source_size, placement.slot)
                    <= u64::from(PlannerPolicy::default().max_cover_crop_per_mille)
        }));
        assert!(
            placements
                .iter()
                .map(|placement| placement.slot.width)
                .collect::<BTreeSet<_>>()
                .len()
                > 1
                || placements
                    .iter()
                    .map(|placement| placement.slot.height)
                    .collect::<BTreeSet<_>>()
                    .len()
                    > 1
        );
        assert!(validate_deck_plan(&spec, &template(5_500_000), &plan, &limits()).is_valid());
    }

    #[test]
    fn adjacent_media_text_relations_can_form_source_ordered_cards() {
        let mut spec = spec_with_resources(
            vec![
                text_node(3, SemanticRole::Title, SplitPolicy::Never, "Cards"),
                figure_node(4, 90, "wide photo"),
                text_node(
                    5,
                    SemanticRole::Prose,
                    SplitPolicy::Text,
                    "First explanation.",
                ),
                figure_node(6, 91, "portrait photo"),
                text_node(
                    7,
                    SemanticRole::Prose,
                    SplitPolicy::Text,
                    "Second explanation.",
                ),
            ],
            vec![
                DeckResource {
                    id: id(90),
                    kind: ResourceKind::RasterImage,
                    media_type: "image/png".to_owned(),
                    bytes: vec![1].into(),
                    intrinsic_size: Some(PixelSize {
                        width: 1_600,
                        height: 900,
                    }),
                },
                DeckResource {
                    id: id(91),
                    kind: ResourceKind::RasterImage,
                    media_type: "image/png".to_owned(),
                    bytes: vec![1].into(),
                    intrinsic_size: Some(PixelSize {
                        width: 900,
                        height: 1_600,
                    }),
                },
            ],
        );
        spec.logical_slides[0].media_text_relations = vec![
            MediaTextRelation {
                media_node_id: id(4),
                text_node_id: id(5),
                proximity: MediaTextProximity::AdjacentBlocks,
                text_side: MediaTextSide::AfterMedia,
                explicit_caption: false,
            },
            MediaTextRelation {
                media_node_id: id(6),
                text_node_id: id(7),
                proximity: MediaTextProximity::AdjacentBlocks,
                text_side: MediaTextSide::AfterMedia,
                explicit_caption: false,
            },
        ];

        let units = build_flow(
            &spec.logical_slides[0].nodes[1..],
            &spec.logical_slides[0].media_text_relations,
            16,
        )
        .unwrap();
        let groups = group_units(&units);
        let cards =
            related_media_text_groups(&groups, &spec.logical_slides[0].media_text_relations)
                .unwrap();
        assert_eq!(cards.len(), 2);
        assert!(cards.iter().all(FlowGroup::is_related_card));

        let plan = DeckPlanner::default()
            .plan(
                &spec,
                &template(5_500_000),
                &FontCatalog::default(),
                &limits(),
            )
            .unwrap();
        let slots = [id(4), id(5), id(6), id(7)].map(|node| {
            plan.pages[0]
                .regions
                .iter()
                .find(|region| {
                    region
                        .fragments
                        .iter()
                        .any(|fragment| fragment.source_node_id == node)
                })
                .unwrap()
                .placement
        });
        assert_eq!(slots[0], slots[1]);
        assert_eq!(slots[2], slots[3]);
        assert_ne!(slots[0], slots[2]);
        assert_eq!(plan.pages[0].topology.kind, LayoutTopology::FlowColumns);
        assert!(validate_deck_plan(&spec, &template(5_500_000), &plan, &limits()).is_valid());
    }

    #[test]
    fn media_related_to_a_header_keeps_the_first_page_endpoint() {
        let mut spec = spec_with_resources(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Related title"),
            figure_node(4, 90, "wide visual"),
            text_node(5, SemanticRole::Prose, SplitPolicy::Text, &"Continuous prose fills the following pages while the image remains with its related heading. ".repeat(40)),
        ], vec![DeckResource {
            id: id(90), kind: ResourceKind::RasterImage, media_type: "image/png".to_owned(),
            bytes: vec![1].into(), intrinsic_size: Some(PixelSize { width: 256, height: 64 }),
        }]);
        spec.logical_slides[0].media_text_relations = vec![MediaTextRelation {
            media_node_id: id(4),
            text_node_id: id(3),
            proximity: MediaTextProximity::AdjacentBlocks,
            text_side: MediaTextSide::BeforeMedia,
            explicit_caption: false,
        }];
        let template = template(5_500_000);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.pages.len() > 1);
        for node in [id(3), id(4)] {
            assert!(
                plan.pages[0]
                    .regions
                    .iter()
                    .flat_map(|region| &region.fragments)
                    .any(|fragment| fragment.source_node_id == node)
            );
        }
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn long_related_copy_continues_without_isolating_its_media() {
        for text_side in [MediaTextSide::AfterMedia, MediaTextSide::BeforeMedia] {
            let figure = figure_node(4, 90, "wide visual");
            let mut copy = text_node(
                5,
                SemanticRole::Prose,
                SplitPolicy::Text,
                &"Long measured prose accompanies the wide visual while preserving readable type and useful media geometry. ".repeat(14),
            );
            if text_side == MediaTextSide::BeforeMedia {
                copy.source = SourceRange::new("deck.md", 30, 39);
            }
            let nodes = if text_side == MediaTextSide::AfterMedia {
                vec![figure, copy]
            } else {
                vec![copy, figure]
            };
            let mut spec = spec_with_resources(
                nodes,
                vec![DeckResource {
                    id: id(90),
                    kind: ResourceKind::RasterImage,
                    media_type: "image/png".to_owned(),
                    bytes: vec![1].into(),
                    intrinsic_size: Some(PixelSize {
                        width: 256,
                        height: 64,
                    }),
                }],
            );
            spec.logical_slides[0].media_text_relations = vec![MediaTextRelation {
                media_node_id: id(4),
                text_node_id: id(5),
                proximity: MediaTextProximity::AdjacentBlocks,
                text_side,
                explicit_caption: false,
            }];
            let template = template(5_500_000);
            let plan = DeckPlanner::default()
                .plan(&spec, &template, &FontCatalog::default(), &limits())
                .unwrap();
            assert!(plan.pages.len() > 1, "fixture must exercise continuation");
            let media_page = plan
                .pages
                .iter()
                .find(|page| {
                    page.regions
                        .iter()
                        .flat_map(|region| &region.fragments)
                        .any(|fragment| fragment.source_node_id == id(4))
                })
                .unwrap();
            assert!(
                media_page
                    .regions
                    .iter()
                    .flat_map(|region| &region.fragments)
                    .any(|fragment| fragment.source_node_id == id(5)),
                "related media must share a page with some of its text: {text_side:?}"
            );
            assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
        }
    }

    #[test]
    fn extreme_portrait_and_short_related_copy_share_one_readable_page() {
        let mut spec = spec_with_resources(
            vec![
                text_node(3, SemanticRole::Title, SplitPolicy::Never, "Portrait"),
                figure_node(4, 90, "extreme portrait"),
                text_node(
                    5,
                    SemanticRole::Prose,
                    SplitPolicy::Never,
                    "Short copy explains the portrait without overwhelming it.",
                ),
            ],
            vec![DeckResource {
                id: id(90),
                kind: ResourceKind::RasterImage,
                media_type: "image/png".to_owned(),
                bytes: vec![1].into(),
                intrinsic_size: Some(PixelSize {
                    width: 64,
                    height: 256,
                }),
            }],
        );
        spec.logical_slides[0].media_text_relations = vec![MediaTextRelation {
            media_node_id: id(4),
            text_node_id: id(5),
            proximity: MediaTextProximity::AdjacentBlocks,
            text_side: MediaTextSide::AfterMedia,
            explicit_caption: false,
        }];
        let template = template(5_500_000);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();

        assert_eq!(plan.pages.len(), 1);
        let page = &plan.pages[0];
        let located = |node| {
            page.regions
                .iter()
                .find_map(|region| {
                    region
                        .fragments
                        .iter()
                        .find(|fragment| fragment.source_node_id == node)
                        .map(|fragment| (region.placement, fragment))
                })
                .unwrap()
        };
        let (media_slot, media) = located(id(4));
        let (text_slot, text) = located(id(5));
        assert!(matches!(media_slot, RegionPlacement::Slot(_)));
        assert!(matches!(text_slot, RegionPlacement::Slot(_)));
        assert!(
            media.frame.x.saturating_add(media.frame.width) <= text.frame.x,
            "source-first portrait must keep image left: {:?} {:?}",
            media.frame,
            text.frame
        );
        assert!(
            media.frame.width.min(media.frame.height)
                >= PlannerPolicy::default().readable_media_floor
        );
        assert!(text.type_choice.font_size >= PlannerPolicy::default().readable_floor);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn zero_font_step_terminates_for_an_overflowing_portrait_caption() {
        let spec = spec_with_resources(
            vec![
                text_node(3, SemanticRole::Title, SplitPolicy::Never, "Portrait"),
                figure_node(4, 90, "portrait"),
                text_node(
                    5,
                    SemanticRole::Caption,
                    SplitPolicy::Never,
                    &"Caption\n".repeat(200),
                ),
            ],
            vec![DeckResource {
                id: id(90),
                kind: ResourceKind::RasterImage,
                media_type: "image/png".to_owned(),
                bytes: vec![1].into(),
                intrinsic_size: Some(PixelSize {
                    width: 64,
                    height: 256,
                }),
            }],
        );
        let result = DeckPlanner::new(PlannerPolicy {
            font_step: 0,
            ..PlannerPolicy::default()
        })
        .plan(
            &spec,
            &template(5_500_000),
            &FontCatalog::default(),
            &limits(),
        );
        let plan = result.expect("a recoverable overflow keeps a complete failure inventory");
        assert_eq!(plan.failed_slides, vec![id(2)]);
        assert!(plan.pages.is_empty());
        assert!(
            plan.diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == DeckDiagnosticCode::PLAN_ATOMIC_OVERFLOW)
        );
        assert!(validate_deck_plan(&spec, &template(5_500_000), &plan, &limits()).is_valid());
    }

    #[test]
    fn data_bearing_media_and_gallery_images_always_contain() {
        let mut spec = gallery_spec(&[(1_600, 900), (900, 1_600)]);
        let gallery = spec.logical_slides[0].nodes.pop().unwrap();
        spec.logical_slides[0].nodes.extend([
            figure_node(30, 130, "standalone photograph"),
            SemanticNode {
                id: id(31),
                source: range(310),
                role: SemanticRole::Diagram,
                split: SplitPolicy::Never,
                content: SemanticContent::Svg(wasmppt_deck::SvgContent {
                    resource_id: id(131),
                    fallback_resource_id: None,
                    source_text: Some("flowchart".to_owned()),
                }),
            },
            gallery,
        ]);
        spec.resources.extend([
            DeckResource {
                id: id(130),
                kind: ResourceKind::RasterImage,
                media_type: "image/png".to_owned(),
                bytes: vec![1].into(),
                intrinsic_size: Some(PixelSize {
                    width: 1_600,
                    height: 900,
                }),
            },
            DeckResource {
                id: id(131),
                kind: ResourceKind::Svg,
                media_type: "image/svg+xml".to_owned(),
                bytes: br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 9"/>"#
                    .to_vec()
                    .into(),
                intrinsic_size: Some(PixelSize {
                    width: 1_600,
                    height: 900,
                }),
            },
        ]);
        let plan = DeckPlanner::default()
            .plan(
                &spec,
                &template(5_500_000),
                &FontCatalog::default(),
                &limits(),
            )
            .unwrap();

        for node in [id(30), id(31)] {
            assert_eq!(
                plan.pages
                    .iter()
                    .flat_map(fragments)
                    .find(|fragment| fragment.source_node_id == node)
                    .unwrap()
                    .media
                    .unwrap()
                    .fit,
                ContentFit::Contain
            );
        }
        assert!(plan.pages.iter().flat_map(fragments).any(|fragment| {
            fragment.source_node_id == id(10)
                && fragment
                    .media
                    .is_some_and(|media| media.fit == ContentFit::Contain)
        }));
        assert!(validate_deck_plan(&spec, &template(5_500_000), &plan, &limits()).is_valid());
    }

    #[test]
    fn contained_media_uses_an_aspect_preserving_frame_inside_template_margins() {
        for (width, height) in [(4_000, 1_000), (1_000, 1_000), (1_000, 4_000)] {
            let mut spec = gallery_spec(&[(width, height)]);
            let gallery = spec.logical_slides[0].nodes.pop().unwrap();
            let SemanticContent::Children(mut children) = gallery.content else {
                unreachable!();
            };
            let figure = children.pop().unwrap();
            let figure_id = figure.id;
            spec.logical_slides[0].nodes.push(figure);
            let mut template = template(5_500_000);
            template.regions[1].margins = TextMargins {
                left: 110_000,
                top: 120_000,
                right: 130_000,
                bottom: 140_000,
            };

            let plan = DeckPlanner::default()
                .plan(&spec, &template, &FontCatalog::default(), &limits())
                .unwrap();
            let fragment = plan
                .pages
                .iter()
                .flat_map(fragments)
                .find(|fragment| fragment.source_node_id == figure_id)
                .unwrap();
            let error = (i128::from(fragment.frame.width) * i128::from(height)
                - i128::from(fragment.frame.height) * i128::from(width))
            .abs();

            assert_eq!(fragment.media.unwrap().fit, ContentFit::Contain);
            assert!(error <= i128::from(width.max(height)));
            assert!(fragment.frame.x >= template.regions[1].frame.x + 110_000);
            assert!(fragment.frame.y >= template.regions[1].frame.y + 120_000);
            assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
        }
    }

    #[test]
    fn compiled_envelope_uses_media_bleed_for_an_extreme_portrait() {
        let mut spec = gallery_spec(&[(300, 1_200)]);
        let gallery = spec.logical_slides[0].nodes.pop().unwrap();
        let SemanticContent::Children(mut children) = gallery.content else {
            unreachable!();
        };
        let figure = children.pop().unwrap();
        let figure_id = figure.id;
        spec.logical_slides[0].nodes.push(figure);
        let mut template = template(4_526_280);
        template.page_size = wasmppt_deck::EmuSize {
            width: 12_192_000,
            height: 6_858_000,
        };
        let safe = EmuRect {
            x: 713_232,
            y: 1_600_200,
            width: 10_744_200,
            height: 4_526_280,
        };
        let bleed = EmuRect {
            x: 384_048,
            y: 1_280_160,
            width: 11_430_000,
            height: 5_120_640,
        };
        template.regions[1].frame = safe;
        template.regions[1].bleed_frame = Some(bleed);
        template.regions[1].margins = TextMargins {
            left: 91_440,
            top: 45_720,
            right: 91_440,
            bottom: 45_720,
        };

        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        let fragment = plan
            .pages
            .iter()
            .flat_map(fragments)
            .find(|fragment| fragment.source_node_id == figure_id)
            .unwrap();
        let visible = fragment.media.unwrap().visible_frame;
        let aspect_error =
            (i128::from(visible.width) * 1_200 - i128::from(visible.height) * 300).abs();

        assert!(visible.is_within(bleed));
        assert!(!visible.is_within(safe));
        assert!(aspect_error <= 1_200);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn one_image_uses_context_responsive_measured_geometry() {
        let long_copy = std::iter::repeat_n(
            "Measured copy must retain readable type while the image keeps a useful visual floor",
            18,
        )
        .collect::<Vec<_>>()
        .join(" ");
        for aspect in [(1_600, 900), (1_000, 1_000), (900, 1_600)] {
            let variants =
                [None, Some("Short explanation."), Some(long_copy.as_str())].map(|copy| {
                    let spec = single_media_spec(aspect, copy);
                    let plan = DeckPlanner::default()
                        .plan(
                            &spec,
                            &template(5_500_000),
                            &FontCatalog::default(),
                            &limits(),
                        )
                        .unwrap();
                    assert!(
                        validate_deck_plan(&spec, &template(5_500_000), &plan, &limits())
                            .is_valid()
                    );
                    let media = plan
                        .pages
                        .iter()
                        .flat_map(fragments)
                        .find(|fragment| fragment.source_node_id == id(4))
                        .and_then(|fragment| fragment.media)
                        .unwrap();
                    assert_eq!(media.fit, ContentFit::Contain);
                    assert!(
                        media.visible_frame.width.min(media.visible_frame.height)
                            >= PlannerPolicy::default().readable_media_floor
                    );
                    (plan, media)
                });

            assert_ne!(variants[0].1.slot, variants[1].1.slot);
            assert!(
                variants[1].1.slot != variants[2].1.slot || variants[2].0.pages.len() > 1,
                "long measured demand must change geometry or continue"
            );
        }
    }

    #[test]
    fn long_flow_uses_balanced_contiguous_columns() {
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Agenda"),
            list_node(4, 10),
        ]);
        let template = template(1_400_000);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();

        let column_page = plan
            .pages
            .iter()
            .find(|page| page.topology.kind == LayoutTopology::FlowColumns)
            .expect("long flow should select a column topology");
        let mut items = BTreeMap::<u16, u32>::new();
        for region in &column_page.regions {
            let RegionPlacement::Slot(slot) = region.placement else {
                continue;
            };
            for fragment in &region.fragments {
                if let FragmentSlice::ListItems { start, end } = fragment.slice {
                    *items.entry(slot).or_default() += end - start;
                }
            }
        }
        let loads = items.values().copied().collect::<Vec<_>>();
        assert!(loads.len() >= 2);
        assert!(loads.iter().max().unwrap() - loads.iter().min().unwrap() <= 1);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn same_role_paragraphs_do_not_use_weighted_columns() {
        for split in [SplitPolicy::Text, SplitPolicy::Never] {
            let spec = unequal_paragraph_demand(SemanticRole::Prose, split);
            let template = template(2_800_000);
            let plan = DeckPlanner::default()
                .plan(&spec, &template, &FontCatalog::default(), &limits())
                .unwrap();
            assert!(
                plan.pages
                    .iter()
                    .all(|page| page.topology.kind != LayoutTopology::WeightedSplit)
            );
            assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
        }
    }

    #[test]
    fn separate_same_role_nodes_use_equal_width_flow() {
        let mut nodes = vec![text_node(
            3,
            SemanticRole::Title,
            SplitPolicy::Never,
            "Sources",
        )];
        for index in 0..9u8 {
            nodes.push(text_node(
                index + 4,
                SemanticRole::Prose,
                SplitPolicy::Text,
                "Continuous content flows across equal columns.",
            ));
        }
        let spec = spec(nodes);
        let template = template(3_600_000);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert_eq!(plan.pages.len(), 1);
        let page = &plan.pages[0];
        assert_eq!(page.topology.kind, LayoutTopology::FlowColumns);
        let mut widths = BTreeMap::new();
        for region in &page.regions {
            if let RegionPlacement::Slot(slot) = region.placement {
                let previous = widths.insert(slot, region.frame.width);
                assert!(previous.is_none_or(|width| width == region.frame.width));
            }
        }
        let widths = widths.values().copied().collect::<Vec<_>>();
        assert_eq!(widths.len(), 2);
        assert!((widths[0] - widths[1]).abs() <= 1);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn one_indivisible_relation_does_not_allocate_a_weighted_split() {
        let nodes = vec![
            text_node(
                4,
                SemanticRole::Quote,
                SplitPolicy::Text,
                "An authored quotation.",
            ),
            text_node(5, SemanticRole::Credit, SplitPolicy::Never, "Its author"),
        ];
        let units = build_flow(&nodes, &[], 100).unwrap();
        let groups = group_units(&units);
        assert_eq!(groups.len(), 1);
        for pattern in [Pattern::WeightedStart, Pattern::WeightedEnd] {
            assert!(pattern.assignments(&groups, 2, None).is_empty());
        }
    }

    #[test]
    fn different_role_content_can_use_weighted_columns() {
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Mixed roles"),
            text_node(
                4,
                SemanticRole::Prose,
                SplitPolicy::Text,
                &"continuous content ".repeat(8),
            ),
            text_node(
                5,
                SemanticRole::Credit,
                SplitPolicy::Never,
                "Author and institution",
            ),
        ]);
        let template = template(5_500_000);
        let units = build_flow(&spec.logical_slides[0].nodes[1..], &[], 100).unwrap();
        let groups = group_units(&units);
        let planner = DeckPlanner::default();
        let fonts = FontCatalog::default();
        let mut measurer = Measurer::new(&fonts, &spec, &planner.policy.limits);
        let mut work = 0;
        assert!(
            planner
                .fit_candidate(
                    Pattern::WeightedStart,
                    &groups,
                    &template.regions[1],
                    &[],
                    &mut measurer,
                    &mut work
                )
                .unwrap()
                .is_some()
        );
        let plan = planner.plan(&spec, &template, &fonts, &limits()).unwrap();
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    fn unequal_paragraph_demand(second_role: SemanticRole, split: SplitPolicy) -> DeckSpec {
        let mut nodes = vec![text_node(
            3,
            SemanticRole::Title,
            SplitPolicy::Never,
            "Sources",
        )];
        for index in 0..9u8 {
            let (role, repeats) = if index < 4 {
                (SemanticRole::Prose, 15)
            } else {
                (second_role, 5)
            };
            let text = std::iter::repeat_n("continuous content", repeats)
                .collect::<Vec<_>>()
                .join(" ");
            nodes.push(text_node(index + 4, role, split, &text));
        }
        spec(nodes)
    }

    #[test]
    fn measured_flow_reuses_space_and_continues_only_when_geometry_requires_it() {
        for items in [11, 16, 17, 18] {
            let spec = spec(vec![
                text_node(3, SemanticRole::Title, SplitPolicy::Never, "Agenda"),
                list_node(4, items),
            ]);
            for height in [1_400_000, 5_500_000] {
                let template = template(height);
                let plan = DeckPlanner::default()
                    .plan(&spec, &template, &FontCatalog::default(), &limits())
                    .unwrap();
                assert!(plan.failed_slides.is_empty());
                assert_eq!(
                    plan.pages
                        .iter()
                        .map(|page| list_items_by_slot(page, id(4)).into_iter().sum::<u32>())
                        .sum::<u32>(),
                    u32::from(items)
                );
                if height == 5_500_000 {
                    assert_eq!(plan.pages.len(), 1);
                }
                for page in &plan.pages {
                    let loads = list_items_by_slot(page, id(4));
                    assert!(!loads.contains(&0));
                    assert!(loads.iter().max().unwrap() - loads.iter().min().unwrap() <= 1);
                }
                assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
            }
        }
    }

    #[test]
    fn serious_font_compression_costs_more_than_an_extra_page() {
        let compressed = CandidateScore {
            typography: quality::compression_demerits(2800, 2200),
            ..CandidateScore::default()
        };
        assert!(compressed.demerits() > 2 * quality::PAGE_DEMERITS);
        let modest = CandidateScore {
            typography: quality::compression_demerits(2800, 2700),
            ..CandidateScore::default()
        };
        assert!(modest.demerits() < 2 * quality::PAGE_DEMERITS);
    }

    #[test]
    fn authored_figure_caption_relation_stays_on_one_page() {
        let spec = spec_with_resources(
            vec![
                text_node(3, SemanticRole::Title, SplitPolicy::Never, "Heading"),
                SemanticNode {
                    id: id(4),
                    source: range(40),
                    role: SemanticRole::Figure,
                    split: SplitPolicy::Never,
                    content: SemanticContent::Image(ImageContent {
                        resource_id: id(90),
                        alt_text: "wide figure".to_owned(),
                    }),
                },
                text_node(
                    5,
                    SemanticRole::Caption,
                    SplitPolicy::Text,
                    "Figure caption.",
                ),
            ],
            vec![DeckResource {
                id: id(90),
                kind: ResourceKind::RasterImage,
                media_type: "image/png".to_owned(),
                bytes: vec![1].into(),
                intrinsic_size: Some(PixelSize {
                    width: 2_000,
                    height: 100,
                }),
            }],
        );
        let plan = DeckPlanner::new(PlannerPolicy {
            readable_media_floor: 40_000,
            ..PlannerPolicy::default()
        })
        .plan(
            &spec,
            &template(1_000_000),
            &FontCatalog::default(),
            &limits(),
        )
        .unwrap();

        let figure_page = page_containing(&plan, id(4));
        let caption_page = page_containing(&plan, id(5));
        assert_eq!(figure_page, caption_page);
    }

    #[test]
    fn repeated_table_headers_are_metadata_not_duplicate_source_rows() {
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Heading"),
            table_node(4, 6, 1),
        ]);
        let template = template(1_300_000);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();

        assert!(plan.pages.len() > 1);
        let table_fragments = plan
            .pages
            .iter()
            .flat_map(fragments)
            .filter(|fragment| fragment.source_node_id == id(4))
            .collect::<Vec<_>>();
        assert_eq!(table_fragments[0].repeat_table_header_rows, 0);
        assert!(
            table_fragments[1..]
                .iter()
                .any(|fragment| fragment.repeat_table_header_rows == 1)
        );
        let mut expected_start = 0;
        for page in &plan.pages {
            let fragments = fragments(page)
                .filter(|fragment| fragment.source_node_id == id(4))
                .collect::<Vec<_>>();
            assert_eq!(fragments.len(), 1, "one editable table is emitted per page");
            let FragmentSlice::TableRows { start, end } = fragments[0].slice else {
                panic!("continued table must retain a contiguous row range");
            };
            assert_eq!(start, expected_start);
            assert!(end > start);
            if start > 0 {
                assert_eq!(fragments[0].repeat_table_header_rows, 1);
            }
            expected_start = end;
        }
        assert_eq!(expected_start, 6);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn table_continuations_keep_adjacent_content_and_header_ownership() {
        for row_count in [3, 8, 12] {
            for header_rows in [0, 1, 2] {
                for height in [1_300_000, 2_600_000, 5_500_000] {
                    for before in [false, true] {
                        let table = table_node(4, row_count, header_rows);
                        let note = text_node(
                            5,
                            SemanticRole::Prose,
                            SplitPolicy::Text,
                            "부분집합을 실제로 복사해 출력한다면 원소 기록 비용도 별도로 고려해야 한다.",
                        );
                        let mut nodes = vec![text_node(
                            3,
                            SemanticRole::Title,
                            SplitPolicy::Never,
                            "Growth",
                        )];
                        if before {
                            nodes.extend([note, table]);
                        } else {
                            nodes.extend([table, note]);
                        }
                        let spec = spec(nodes);
                        let template = template(height);
                        let plan = DeckPlanner::default()
                        .plan(&spec, &template, &FontCatalog::default(), &limits())
                        .unwrap_or_else(|error| {
                            panic!(
                                "headers={header_rows}, height={height}, before={before}: {error:?}"
                            )
                        });
                        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
                        if height == 5_500_000 && row_count == 3 {
                            assert_eq!(
                                plan.pages.len(),
                                1,
                                "a short table and explanation fit together in either source order"
                            );
                        }
                        for page in &plan.pages {
                            assert!(
                                fragments(page)
                                    .filter(|fragment| fragment.source_node_id == id(4))
                                    .count()
                                    <= 1,
                                "contiguous rows stay in one editable table per page"
                            );
                        }
                        assert!(
                            plan.pages
                                .iter()
                                .flat_map(fragments)
                                .any(|fragment| fragment.source_node_id == id(5))
                        );
                        for fragment in plan.pages.iter().flat_map(fragments) {
                            if fragment.source_node_id != id(4) {
                                assert_eq!(fragment.repeat_table_header_rows, 0);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn table_pages_support_lists_code_sections_and_independent_tables() {
        for kind in ["list", "code", "section", "table"] {
            let following = match kind {
                "list" => list_node(5, 2),
                "code" => code_node(5, "first line\nsecond line"),
                "section" => {
                    text_node(5, SemanticRole::Section, SplitPolicy::Never, "Next section")
                }
                _ => {
                    let mut table = table_node(5, 8, 2);
                    let SemanticContent::Table(content) = &mut table.content else {
                        unreachable!()
                    };
                    content.columns[0].id = id(150);
                    for (index, row) in content.rows.iter_mut().enumerate() {
                        row.id = id(160 + index as u8);
                        row.cells[0].id = id(170 + index as u8);
                    }
                    table
                }
            };
            // A section keeps its first child in the same indivisible group.
            let mut nodes = vec![
                text_node(3, SemanticRole::Title, SplitPolicy::Never, "Mixed"),
                table_node(4, 8, 1),
            ];
            nodes.push(following);
            nodes.push(text_node(
                6,
                SemanticRole::Prose,
                SplitPolicy::Text,
                "Concluding explanation.",
            ));
            let spec = spec(nodes);
            let template = template(2_600_000);
            let plan = DeckPlanner::default()
                .plan(&spec, &template, &FontCatalog::default(), &limits())
                .unwrap_or_else(|error| panic!("{kind}: {error:?}"));
            assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
            if kind == "table" {
                assert!(
                    plan.pages
                        .iter()
                        .flat_map(fragments)
                        .any(|fragment| fragment.source_node_id == id(5)
                            && fragment.repeat_table_header_rows == 2)
                );
            }
            for page in &plan.pages {
                for identity in [id(4), id(5)] {
                    let table_fragments = fragments(page)
                        .filter(|fragment| {
                            fragment.source_node_id == identity
                                && matches!(fragment.slice, FragmentSlice::TableRows { .. })
                        })
                        .count();
                    assert!(
                        table_fragments <= 1,
                        "one native table per source table on each page"
                    );
                }
            }
        }
    }

    #[test]
    fn trailing_empty_list_item_remains_in_the_editable_plan() {
        let mut list = list_node(4, 3);
        let SemanticContent::List(content) = &mut list.content else {
            unreachable!();
        };
        content.items[2].blocks.clear();
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Draft"),
            list,
        ]);
        let template = template(5_500_000);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        let slices = plan
            .pages
            .iter()
            .flat_map(fragments)
            .filter(|fragment| fragment.source_node_id == id(4))
            .map(|fragment| fragment.slice)
            .collect::<Vec<_>>();

        assert_eq!(slices, [FragmentSlice::ListItems { start: 0, end: 3 }]);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn contiguous_table_rows_coalesce_into_one_editable_page_slice() {
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Heading"),
            table_node(4, 6, 1),
        ]);
        let template = template(5_500_000);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();

        let table_fragments = plan
            .pages
            .iter()
            .flat_map(fragments)
            .filter(|fragment| fragment.source_node_id == id(4))
            .collect::<Vec<_>>();
        assert_eq!(table_fragments.len(), 1);
        assert_eq!(
            table_fragments[0].slice,
            FragmentSlice::TableRows { start: 0, end: 6 }
        );
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn contiguous_prose_list_and_code_ranges_coalesce_per_page_lane() {
        let cases = [
            (
                text_node(
                    4,
                    SemanticRole::Prose,
                    SplitPolicy::Text,
                    "One. Two. Three. Four.",
                ),
                FragmentSlice::Text { start: 0, end: 22 },
            ),
            (
                list_node(4, 4),
                FragmentSlice::ListItems { start: 0, end: 4 },
            ),
            (
                code_node(4, "one\ntwo\nthree\nfour\n"),
                FragmentSlice::CodeLines { start: 0, end: 4 },
            ),
        ];
        for (node, expected) in cases {
            let spec = spec(vec![
                text_node(3, SemanticRole::Title, SplitPolicy::Never, "Heading"),
                node,
            ]);
            let template = template(5_500_000);
            let plan = DeckPlanner::default()
                .plan(&spec, &template, &FontCatalog::default(), &limits())
                .unwrap();
            let content = plan
                .pages
                .iter()
                .flat_map(fragments)
                .filter(|fragment| fragment.source_node_id == id(4))
                .collect::<Vec<_>>();
            assert_eq!(content.len(), 1);
            assert_eq!(content[0].slice, expected);
            assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
        }
    }

    #[test]
    fn text_measurement_reuses_width_across_remaining_frame_heights() {
        let spec = spec(vec![text_node(
            4,
            SemanticRole::Prose,
            SplitPolicy::Text,
            "Reusable text.",
        )]);
        let template = template(5_500_000);
        let fonts = FontCatalog::default();
        let limits = PlannerLimits {
            max_measurements: 1,
            ..PlannerLimits::default()
        };
        let mut measurer = Measurer::new(&fonts, &spec, &limits);
        let body = &template.regions[1];
        let node = &spec.logical_slides[0].nodes[0];
        let initial = measurer
            .measure(node, FragmentSlice::Whole, body, body.frame, 2_000, 0)
            .unwrap();
        let smaller = EmuRect {
            height: body.frame.height / 2,
            ..body.frame
        };
        assert_eq!(
            measurer
                .measure(node, FragmentSlice::Whole, body, smaller, 2_000, 0)
                .unwrap()
                .height,
            initial.height
        );
    }

    #[test]
    fn code_and_formula_adjacent_code_share_measured_width_contracts() {
        let mut inline = text_node(
            4,
            SemanticRole::Prose,
            SplitPolicy::Text,
            "iiiiiiiiiiiiiiiiiiii",
        );
        if let SemanticContent::Text(text) = &mut inline.content {
            text.runs[0].marks.inline_code = true;
        }
        let spec = spec(vec![inline, code_node(5, "WWWWWWWWWW")]);
        let template = template(5_500_000);
        let fonts = FontCatalog::default();
        let planner = DeckPlanner::default();
        let mut measurer = Measurer::new(&fonts, &spec, &planner.policy.limits);
        let body = &template.regions[1];
        let node = &spec.logical_slides[0].nodes[0];
        assert_eq!(
            measurer.inline_text_width(node, FragmentSlice::Whole, body, 2_000),
            3_048_000
        );
        let measured = measurer
            .measure(node, FragmentSlice::Whole, body, body.frame, 2_000, 0)
            .unwrap();
        assert_eq!(measured.width.min, 3_048_000);
        let code = &spec.logical_slides[0].nodes[1];
        assert_eq!(
            measurer
                .measure(code, FragmentSlice::Whole, body, body.frame, 2_000, 0)
                .unwrap()
                .width
                .min,
            1_524_000
        );
    }

    #[test]
    fn nested_list_indentation_is_included_in_wrapping_width() {
        let mut node = list_node(4, 1);
        if let SemanticContent::List(list) = &mut node.content {
            let mut child = list.items[0].clone();
            child.id = id(10);
            child.blocks = vec![text_node(
                11,
                SemanticRole::ListItem,
                SplitPolicy::Text,
                "aaaaaaaaa aaaaaaaaa",
            )];
            list.items[0].children.push(wasmppt_deck::ListContent {
                ordered: false,
                start: 1,
                items: vec![child],
            });
        }
        let spec = spec(vec![node]);
        let template = template(5_500_000);
        let mut body = template.regions[1].clone();
        body.text_levels[0].margin_left = None;
        let frame = EmuRect {
            width: 2_800_000,
            ..body.frame
        };
        let fonts = FontCatalog::default();
        let planner = DeckPlanner::default();
        let mut measurer = Measurer::new(&fonts, &spec, &planner.policy.limits);
        let measured = measurer
            .measure(
                &spec.logical_slides[0].nodes[0],
                FragmentSlice::Whole,
                &body,
                frame,
                2_000,
                0,
            )
            .unwrap();
        assert_eq!(measured.height, measure::text_line_height(2_000) * 3);
    }

    #[test]
    fn continuous_ranges_are_measured_as_the_composed_shape() {
        for node in [
            text_node(
                4,
                SemanticRole::Prose,
                SplitPolicy::Text,
                "A. Writer. B. Researcher. Journal. vol. 12. no. 3. pp. 100–120.",
            ),
            list_node(4, 4),
            code_node(4, "one\ntwo\nthree\nfour\n"),
        ] {
            let spec = spec(vec![node]);
            let template = template(5_500_000);
            let fonts = FontCatalog::default();
            let planner = DeckPlanner::default();
            let plan = planner.plan(&spec, &template, &fonts, &limits()).unwrap();
            let body = &template.regions[1];
            let mut measurer = Measurer::new(&fonts, &spec, &planner.policy.limits);
            for fragment in plan.pages.iter().flat_map(fragments) {
                let measured = measurer
                    .measure(
                        &spec.logical_slides[0].nodes[0],
                        fragment.slice,
                        body,
                        fragment.frame,
                        fragment.type_choice.font_size,
                        0,
                    )
                    .unwrap();
                assert_eq!(
                    fragment.frame.height, measured.height,
                    "{:?}",
                    fragment.slice
                );
            }
        }
    }

    #[test]
    fn sentence_breaks_do_not_limit_a_physically_fitting_paragraph() {
        let text = "A. ".repeat(200);
        let spec = spec(vec![text_node(
            4,
            SemanticRole::Prose,
            SplitPolicy::Text,
            &text,
        )]);
        let template = template(5_500_000);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert_eq!(plan.pages.len(), 1);
        assert_eq!(fragments(&plan.pages[0]).count(), 1);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn hard_line_breaks_keep_the_only_fitting_column_cut() {
        let spec = spec(vec![text_node(
            4,
            SemanticRole::Prose,
            SplitPolicy::Text,
            "AAAAAAAAAA\n\na\n\nb\n\nc",
        )]);
        let mut template = template(measure::text_line_height(1_400) * 4);
        template.regions[1].frame.width = 3_400_000;
        template.regions[1].text_levels[0].font_size = Some(1_400);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert_eq!(plan.pages.len(), 1);
        assert_eq!(plan.pages[0].topology.kind, LayoutTopology::FlowColumns);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn sentence_dense_continuations_stay_within_default_work_bounds() {
        let text = "a. ".repeat(200);
        let spec = spec(vec![text_node(
            4,
            SemanticRole::Prose,
            SplitPolicy::Text,
            &text,
        )]);
        let template = template(measure::text_line_height(2_000) * 2);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.pages.len() > 1);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn an_atomic_tail_can_restore_a_stack_candidate() {
        let mut nodes = (4..13)
            .map(|index| text_node(index, SemanticRole::Prose, SplitPolicy::Text, "Short."))
            .collect::<Vec<_>>();
        nodes.push(text_node(
            13,
            SemanticRole::Credit,
            SplitPolicy::Never,
            "Atomic tail",
        ));
        let spec = spec(nodes);
        let units = build_flow(&spec.logical_slides[0].nodes, &[], 100).unwrap();
        let groups = group_units(&units);
        let planner = DeckPlanner::default();
        let fonts = FontCatalog::default();
        let template = template(5_500_000);
        let mut measurer = Measurer::new(&fonts, &spec, &planner.policy.limits);
        let pages = planner
            .candidate_pages(
                PaginationRequest {
                    groups: &groups,
                    region: &template.regions[1],
                    slide_id: id(2),
                    relations: &[],
                    first_page_nodes: &[],
                    allow_weak_separation: false,
                },
                0,
                &mut measurer,
                &mut Vec::new(),
                &mut 0,
            )
            .unwrap();
        assert!(pages.iter().any(|page| page.end == groups.len() && page.topology.kind == LayoutTopology::Stack));
    }

    #[test]
    fn bounded_flow_partitions_include_a_balanced_cut_for_long_text() {
        let node = text_node(
            4,
            SemanticRole::Prose,
            SplitPolicy::Text,
            &"A. ".repeat(600),
        );
        let units = build_flow(std::slice::from_ref(&node), &[], 1_000).unwrap();
        let groups = group_units(&units);
        let assignments = bounded_flow_assignments(&groups, 2, 8, None);
        assert_eq!(
            assignments[0].iter().filter(|slot| **slot == 0).count(),
            groups.len().div_ceil(2)
        );
        assert!(assignments.len() <= 256);
    }

    #[test]
    fn bounded_partition_search_reaches_the_only_legal_three_column_cut() {
        let assignments = bounded_contiguous_assignments(36, 3, 12);
        assert_eq!(
            assignments,
            vec![(0..36).map(|index| index / 12).collect::<Vec<_>>()]
        );
    }

    #[test]
    fn atomic_content_that_cannot_fit_fails_at_the_readable_floor() {
        let spec = spec_with_resources(
            vec![
                text_node(3, SemanticRole::Title, SplitPolicy::Never, "Heading"),
                SemanticNode {
                    id: id(4),
                    source: range(40),
                    role: SemanticRole::Figure,
                    split: SplitPolicy::Never,
                    content: SemanticContent::Image(ImageContent {
                        resource_id: id(90),
                        alt_text: "tall figure".to_owned(),
                    }),
                },
            ],
            vec![DeckResource {
                id: id(90),
                kind: ResourceKind::RasterImage,
                media_type: "image/png".to_owned(),
                bytes: vec![1].into(),
                intrinsic_size: Some(PixelSize {
                    width: 100,
                    height: 2_000,
                }),
            }],
        );
        let plan = DeckPlanner::default()
            .plan(
                &spec,
                &template(650_000),
                &FontCatalog::default(),
                &limits(),
            )
            .unwrap();
        assert_eq!(plan.failed_slides, vec![spec.logical_slides[0].id]);
        assert!(plan.pages.is_empty());
        assert!(
            plan.diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == DeckDiagnosticCode::PLAN_ATOMIC_OVERFLOW)
        );
    }

    #[test]
    fn measured_title_expansion_moves_body_without_shrinking_type() {
        let spec = spec(vec![
            text_node(
                3,
                SemanticRole::Title,
                SplitPolicy::Never,
                "A long measured title that deliberately wraps onto several lines without reducing the preferred title typography",
            ),
            text_node(4, SemanticRole::Prose, SplitPolicy::Text, "Body content"),
        ]);
        let mut template = template(3_000_000);
        template.regions[0].frame.width = 4_500_000;
        template.regions[0].generation_frame = Some(EmuRect {
            height: 3_000_000,
            ..template.regions[0].frame
        });
        template.regions[0].minimum_font_size = 2_400;
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty());
        let fragments = plan.pages[0]
            .regions
            .iter()
            .flat_map(|region| &region.fragments)
            .collect::<Vec<_>>();
        let title = fragments
            .iter()
            .find(|fragment| fragment.source_node_id == id(3))
            .unwrap();
        let body = fragments
            .iter()
            .find(|fragment| fragment.source_node_id == id(4))
            .unwrap();
        assert_eq!(title.type_choice.font_size, 2_800);
        assert!(title.frame.height > template.regions[0].frame.height);
        assert!(body.frame.y >= title.frame.y + title.frame.height);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn visible_continuation_title_reserves_measured_suffix_wrapping_before_body() {
        let mut template = template(1_800_000);
        template.regions[0].frame.width = 1_800_000;
        template.regions[0].generation_frame = Some(EmuRect {
            height: 2_500_000,
            ..template.regions[0].frame
        });
        template.regions[1].generation_frame = Some(EmuRect {
            y: 900_000,
            height: 2_000_000,
            ..template.regions[1].frame
        });
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Results"),
            list_node(4, 18),
        ]);
        let planner = DeckPlanner::default();
        let fonts = FontCatalog::default();
        let (plan, metrics) = planner
            .plan_with_metrics(&spec, &template, &fonts, &limits())
            .unwrap();
        assert!(plan.pages.len() > 1);
        let title = fragments(&plan.pages[0])
            .find(|fragment| fragment.source_node_id == id(3))
            .unwrap();
        let owned = planner.purpose_regions(&template.layouts[0], &template);
        let region = &owned[0];
        let source = &spec.logical_slides[0].nodes[0];
        let SemanticContent::Text(text) = &source.content else {
            unreachable!()
        };
        let mut measurer = Measurer::new(&fonts, &spec, &planner.policy.limits);
        let plain = measurer
            .measure(
                source,
                FragmentSlice::Whole,
                region,
                region.frame,
                title.type_choice.font_size,
                0,
            )
            .unwrap();
        for page in &plan.pages {
            let mut heading = source.clone();
            heading.id = id(90).derive(b"test-heading", page.continuation.ordinal);
            heading.content = SemanticContent::Text(page.continuation.heading_text(text));
            let measured = measurer
                .measure(
                    &heading,
                    FragmentSlice::Whole,
                    region,
                    region.frame,
                    title.type_choice.font_size,
                    0,
                )
                .unwrap();
            assert!(
                measured.height > plain.height,
                "suffix should cause a real additional line"
            );
            assert!(measured.height <= title.frame.height);
            assert!(
                fragments(page)
                    .filter(|fragment| fragment.source_node_id != id(3))
                    .all(|fragment| fragment.frame.y >= title.frame.y + title.frame.height)
            );
        }
        assert!(metrics.measurements <= planner.policy.limits.max_measurements);
        assert!(metrics.candidate_assignments <= planner.policy.limits.max_candidate_assignments);
        assert_eq!(
            plan,
            planner.plan(&spec, &template, &fonts, &limits()).unwrap()
        );
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn candidate_body_type_stays_readable_and_shared_across_dense_and_continued_pages() {
        for purpose in [
            PresentationPurpose::Conference,
            PresentationPurpose::Seminar,
            PresentationPurpose::Handout,
        ] {
            let mut template = template(5_000_000);
            template.regions[1].generation_frame = Some(template.regions[1].frame);
            let sparse_count = if purpose == PresentationPurpose::Handout {
                24
            } else {
                18
            };
            let mut measured = Vec::new();
            for count in [sparse_count, 28, 44] {
                let mut list = list_node(4, count);
                if let SemanticContent::List(content) = &mut list.content {
                    for (index, item) in content.items.iter_mut().enumerate() {
                        item.id = id(4).derive(b"adaptive-item", index as u32);
                        item.blocks[0].id = id(4).derive(b"adaptive-text", index as u32);
                    }
                }
                let mut spec = spec(vec![list]);
                spec.layout.presentation = purpose;
                let planner = DeckPlanner::default();
                let plan = planner
                    .plan(&spec, &template, &FontCatalog::default(), &limits())
                    .unwrap();
                assert!(plan.failed_slides.is_empty());
                assert!(
                    plan.pages
                        .iter()
                        .all(
                            |page| fragments(page).all(|fragment| fragment.type_choice.font_size
                                >= purpose.typography().2
                                && fragment.type_choice.font_size <= purpose.typography().1 + 400)
                        )
                );
                for page in &plan.pages {
                    let sizes = fragments(page)
                        .map(|fragment| fragment.type_choice.font_size)
                        .collect::<BTreeSet<_>>();
                    assert_eq!(
                        sizes.len(),
                        1,
                        "comparable body columns must share one physical-page font: {purpose:?}, count={count}, {sizes:?}"
                    );
                }
                assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
                measured.push(plan);
            }
            assert!(measured[0].pages.len() <= measured[1].pages.len());
            assert!(measured[1].pages.len() <= measured[2].pages.len());
            assert!(
                measured
                    .iter()
                    .flat_map(|plan| &plan.pages)
                    .any(|page| page.topology.slot_count == 2)
            );
            let sparse = fragments(&measured[0].pages[0])
                .map(|fragment| fragment.type_choice.font_size)
                .min()
                .unwrap();
            let dense = fragments(&measured[1].pages[0])
                .map(|fragment| fragment.type_choice.font_size)
                .max()
                .unwrap();
            assert!(
                sparse >= dense,
                "{purpose:?}: sparse {sparse}, dense {dense}"
            );
            assert!(measured[2].pages.len() >= 2);
            for page in &measured[2].pages {
                let recovered = fragments(page)
                    .map(|fragment| fragment.type_choice.font_size)
                    .min()
                    .unwrap();
                assert!(
                    recovered >= purpose.typography().1 && recovered >= dense,
                    "{purpose:?}: continuation {recovered}, dense {dense}"
                );
            }
        }
    }

    #[test]
    fn actual_work_metrics_do_not_change_the_accepted_plan() {
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Question"),
            list_node(4, 12),
        ]);
        let template = template(1_400_000);
        let planner = DeckPlanner::default();
        let fonts = FontCatalog::default();
        let plain = planner.plan(&spec, &template, &fonts, &limits()).unwrap();
        let (measured, metrics) = planner
            .plan_with_metrics(&spec, &template, &fonts, &limits())
            .unwrap();
        assert_eq!(plain, measured);
        assert!(
            metrics.candidate_assignments > 0
                && metrics.candidate_assignments
                    <= PlannerLimits::default().max_candidate_assignments
        );
        assert!(
            metrics.measurements > 0
                && metrics.measurements <= PlannerLimits::default().max_measurements
        );
    }

    #[test]
    fn purpose_changes_replan_all_slides_and_restore_identical_history_independent_geometry() {
        let mut spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Question"),
            text_node(4, SemanticRole::Prose, SplitPolicy::Text, "Ordinary body"),
            text_node(
                5,
                SemanticRole::Caption,
                SplitPolicy::Never,
                "Explicit caption",
            ),
        ]);
        let mut second = spec.logical_slides[0].clone();
        second.id = id(60);
        for (index, node) in second.nodes.iter_mut().enumerate() {
            node.id = id(61 + index as u8);
        }
        spec.logical_slides.push(second);
        let mut template = template(5_500_000);
        template.regions[0].generation_frame = Some(EmuRect {
            height: 1_400_000,
            ..template.regions[0].frame
        });
        template.regions[1].generation_frame = Some(EmuRect {
            y: 600_000,
            height: 6_000_000,
            ..template.regions[1].frame
        });
        let planner = DeckPlanner::default();
        let fonts = FontCatalog::default();
        let original = planner.plan(&spec, &template, &fonts, &limits()).unwrap();
        assert!(original.failed_slides.is_empty());
        for purpose in [
            PresentationPurpose::Conference,
            PresentationPurpose::Seminar,
            PresentationPurpose::Handout,
        ] {
            let mut next = spec.clone();
            next.layout.presentation = purpose;
            let update = planner
                .replan(&spec, &original, &next, &template, &fonts, &limits())
                .unwrap();
            let (title, body, _, caption, _) = purpose.typography();
            for (node, expected) in [(id(3), title), (id(4), body + 400), (id(5), caption)] {
                let fragment = update
                    .plan
                    .pages
                    .iter()
                    .flat_map(fragments)
                    .find(|fragment| fragment.source_node_id == node)
                    .unwrap();
                assert_eq!(fragment.type_choice.font_size, expected);
            }
            if purpose != spec.layout.presentation {
                assert_eq!(update.reused_pages, 0);
                assert_eq!(update.invalidated_logical_slides.len(), 2);
            }
            let restored = planner
                .replan(&next, &update.plan, &spec, &template, &fonts, &limits())
                .unwrap();
            assert_eq!(restored.plan, original);
        }
    }

    #[test]
    fn short_title_reclaims_only_authorized_body_space() {
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Short"),
            text_node(4, SemanticRole::Prose, SplitPolicy::Text, "Body"),
        ]);
        for body_opt_in in [false, true] {
            let mut template = template(5_500_000);
            template.regions[0].generation_frame = Some(EmuRect {
                height: 1_400_000,
                ..template.regions[0].frame
            });
            let original_y = template.regions[1].frame.y;
            if body_opt_in {
                template.regions[1].generation_frame = Some(EmuRect {
                    y: 700_000,
                    height: 5_900_000,
                    ..template.regions[1].frame
                });
            }
            let plan = DeckPlanner::default()
                .plan(&spec, &template, &FontCatalog::default(), &limits())
                .unwrap();
            assert!(plan.failed_slides.is_empty());
            let body = plan
                .pages
                .iter()
                .flat_map(fragments)
                .find(|fragment| fragment.source_node_id == id(4))
                .unwrap();
            assert_eq!(body.frame.y < original_y, body_opt_in);
            assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
        }
    }

    #[test]
    fn caption_lower_bound_uses_its_role_floor() {
        let spec = spec(vec![text_node(
            4,
            SemanticRole::Caption,
            SplitPolicy::Never,
            "Caption",
        )]);
        let mut template = template(260_000);
        template.regions[1].generation_frame = Some(template.regions[1].frame);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty());
        assert_eq!(
            fragments(&plan.pages[0])
                .next()
                .unwrap()
                .type_choice
                .font_size,
            1_600
        );
    }

    #[test]
    fn nested_section_keeps_first_list_item_and_allows_remaining_items_to_continue() {
        let mut heading = text_node(5, SemanticRole::Section, SplitPolicy::Never, "Methods");
        heading.source = SourceRange::new("deck.md", 40, 50);
        let section = SemanticNode {
            id: id(6),
            source: SourceRange::new("deck.md", 40, 1_000),
            role: SemanticRole::Section,
            split: SplitPolicy::Children,
            content: SemanticContent::Children(vec![heading, list_node(4, 20)]),
        };
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Research"),
            section,
        ]);
        let template = template(1_400_000);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty(), "{:?}", plan.diagnostics);
        assert!(plan.pages.len() > 1);
        assert_eq!(page_containing(&plan, id(5)), page_containing(&plan, id(4)));
        assert_eq!(
            plan.pages
                .iter()
                .map(|page| list_items_by_slot(page, id(4)).into_iter().sum::<u32>())
                .sum::<u32>(),
            20
        );
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn nine_wide_caption_cards_keep_a_balanced_five_four_continuation() {
        let mut spec = gallery_spec(&[(4_000, 1_000); 9]);
        let SemanticContent::Children(children) = &mut spec.logical_slides[0].nodes[1].content
        else {
            unreachable!()
        };
        for index in (0..9).rev() {
            let mut caption = text_node(
                30 + index as u8,
                SemanticRole::Caption,
                SplitPolicy::Never,
                "Related copy",
            );
            caption.source = children[index].source.clone();
            children.insert(index + 1, caption);
        }
        let mut template = template(5_500_000);
        template.page_size.width = 12_000_000;
        for region in &mut template.regions {
            region.frame.width = 11_000_000;
        }
        template.regions[1].generation_frame = Some(template.regions[1].frame);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty());
        let counts = plan
            .pages
            .iter()
            .map(|page| {
                fragments(page)
                    .filter(|fragment| fragment.media.is_some())
                    .count()
            })
            .collect::<Vec<_>>();
        assert_eq!(counts, [5, 4]);
    }

    #[test]
    fn equal_gallery_images_with_equal_captions_keep_equal_visual_weight() {
        let (_, _, plan) = captioned_peer_plan((1_600, 900), true);
        assert_uniform_media(&plan);
    }

    #[test]
    fn equal_captioned_images_outside_a_gallery_never_receive_a_hero_slot() {
        let (_, _, plan) = captioned_peer_plan((4_000, 1_000), false);
        assert_ne!(plan.pages[0].topology.kind, LayoutTopology::LeadSupporting);
        assert_uniform_media(&plan);
    }

    #[test]
    fn matching_gallery_peers_keep_equal_weight_beside_a_different_aspect() {
        let (mut spec, template, _) = captioned_peer_plan((1_600, 900), true);
        spec.resources[2].intrinsic_size = Some(PixelSize {
            width: 1_600,
            height: 1_000,
        });
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty());
        assert_eq!(plan.pages.len(), 1);
        let media = fragments(&plan.pages[0])
            .filter_map(|fragment| fragment.media)
            .collect::<Vec<_>>();
        assert_eq!(media.len(), 3);
        assert!(
            media[0]
                .visible_frame
                .height
                .abs_diff(media[1].visible_frame.height)
                <= 2
        );
    }

    #[test]
    fn interleaved_matching_peers_keep_equal_weight_for_every_source_order() {
        for different in 0..3 {
            let (mut spec, template, _) = captioned_peer_plan((1_600, 900), true);
            spec.resources[different].intrinsic_size = Some(PixelSize {
                width: 1_000,
                height: 1_000,
            });
            let plan = DeckPlanner::default()
                .plan(&spec, &template, &FontCatalog::default(), &limits())
                .unwrap();
            assert!(plan.failed_slides.is_empty());
            assert_eq!(plan.pages.len(), 1);
            let peers = fragments(&plan.pages[0])
                .filter_map(|fragment| fragment.media)
                .filter(|media| media.source_size.width == 1_600)
                .collect::<Vec<_>>();
            assert_eq!(peers.len(), 2);
            assert!(
                peers[0]
                    .visible_frame
                    .height
                    .abs_diff(peers[1].visible_frame.height)
                    <= 2,
                "different at {different}: {peers:?}"
            );
        }
    }

    #[test]
    fn unequal_captions_preserve_matching_picture_sizes_and_row_alignment() {
        for gallery in [false, true] {
            for aspect in [(1_000, 1_000), (750, 1_000)] {
                let (mut spec, template, _) = captioned_peer_plan(aspect, gallery);
                let nodes = if gallery {
                    let SemanticContent::Children(children) =
                        &mut spec.logical_slides[0].nodes[1].content
                    else {
                        unreachable!()
                    };
                    children
                } else {
                    &mut spec.logical_slides[0].nodes
                };
                let long = nodes
                    .iter_mut()
                    .filter(|node| node.role == SemanticRole::Caption)
                    .nth(1)
                    .unwrap();
                long.content = text_node(
                    99,
                    SemanticRole::Caption,
                    SplitPolicy::Never,
                    &"Measured observations and uncertainty. ".repeat(3),
                )
                .content;
                let plan = DeckPlanner::default()
                    .plan(&spec, &template, &FontCatalog::default(), &limits())
                    .unwrap();
                assert!(plan.failed_slides.is_empty());
                assert_eq!(plan.pages.len(), 1);
                assert_uniform_media(&plan);
                assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
                let media = fragments(&plan.pages[0])
                    .filter_map(|fragment| fragment.media)
                    .collect::<Vec<_>>();
                for pair in media.windows(2) {
                    if pair[0].slot.y == pair[1].slot.y {
                        assert_eq!(pair[0].visible_frame.y, pair[1].visible_frame.y);
                    }
                }
            }
        }
    }

    #[test]
    fn hard_figures_fit_interleaved_caption_cards_without_splitting() {
        let (mut spec, template, _) = captioned_peer_plan((1_600, 900), true);
        spec.logical_slides[0].nodes[1].role = SemanticRole::Figure;
        spec.logical_slides[0].nodes[1].split = SplitPolicy::Never;
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty(), "{:?}", plan.diagnostics);
        assert_eq!(plan.pages.len(), 1);
        assert_uniform_media(&plan);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn galleries_nested_in_hard_figures_remain_indivisible() {
        let (mut spec, template, _) = captioned_peer_plan((1_600, 900), true);
        let mut gallery = spec.logical_slides[0].nodes.pop().unwrap();
        gallery.id = id(90);
        let mut outer = gallery.clone();
        outer.id = id(91);
        outer.role = SemanticRole::Figure;
        outer.split = SplitPolicy::Never;
        outer.content = SemanticContent::Children(vec![gallery]);
        spec.logical_slides[0].nodes.push(outer);
        let units = build_flow(&spec.logical_slides[0].nodes[1..], &[], 100).unwrap();
        assert!(units.iter().all(|unit| unit.group == units[0].group));
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty(), "{:?}", plan.diagnostics);
        assert_eq!(plan.pages.len(), 1);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn section_heading_cannot_cut_an_existing_indivisible_figure_group() {
        let (mut spec, template, _) = captioned_peer_plan((1_000, 1_000), true);
        let figure = &mut spec.logical_slides[0].nodes[1];
        figure.role = SemanticRole::Figure;
        figure.split = SplitPolicy::Never;
        let SemanticContent::Children(children) = &mut figure.content else {
            unreachable!()
        };
        for caption in children
            .iter_mut()
            .filter(|node| node.role == SemanticRole::Caption)
        {
            caption.content = text_node(
                98,
                SemanticRole::Caption,
                SplitPolicy::Never,
                &"Measurements and uncertainties. ".repeat(25),
            )
            .content;
        }
        spec.logical_slides[0].nodes.insert(
            1,
            text_node(
                80,
                SemanticRole::Section,
                SplitPolicy::Never,
                "Section heading",
            ),
        );
        let units = build_flow(&spec.logical_slides[0].nodes[1..], &[], 1000).unwrap();
        assert!(units.iter().all(|unit| unit.group == units[0].group));
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        if plan.failed_slides.is_empty() {
            assert_eq!(plan.pages.len(), 1);
        } else {
            assert!(plan.pages.is_empty());
        }
    }

    #[test]
    fn section_heading_keeps_physically_fitting_hard_caption_cards_available() {
        let (mut spec, template, _) = captioned_peer_plan((1_600, 900), true);
        let figure = &mut spec.logical_slides[0].nodes[1];
        figure.role = SemanticRole::Figure;
        figure.split = SplitPolicy::Never;
        spec.logical_slides[0].nodes.insert(
            1,
            text_node(
                80,
                SemanticRole::Section,
                SplitPolicy::Never,
                "Section heading",
            ),
        );
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty(), "{:?}", plan.diagnostics);
        assert_eq!(plan.pages.len(), 1);
        assert_uniform_media(&plan);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn explicit_caption_link_preserves_the_whole_group_at_both_endpoints() {
        let (mut spec, _, _) = captioned_peer_plan((1_600, 900), true);
        let figure = &mut spec.logical_slides[0].nodes[1];
        figure.role = SemanticRole::Figure;
        figure.split = SplitPolicy::Never;
        let outer = text_node(
            80,
            SemanticRole::Caption,
            SplitPolicy::Never,
            "Caption for the whole figure",
        );
        spec.logical_slides[0].nodes.insert(1, outer);
        let relations = [MediaTextRelation {
            media_node_id: id(11),
            text_node_id: id(80),
            proximity: MediaTextProximity::AdjacentBlocks,
            text_side: MediaTextSide::BeforeMedia,
            explicit_caption: true,
        }];
        let units = build_flow(&spec.logical_slides[0].nodes[1..], &relations, 100).unwrap();
        assert!(units.iter().all(|unit| unit.group == units[0].group));
    }

    fn captioned_peer_plan(
        aspect: (u32, u32),
        gallery: bool,
    ) -> (DeckSpec, DeckTemplatePlan, DeckPlan) {
        let mut spec = gallery_spec(&[aspect; 3]);
        let SemanticContent::Children(children) = &mut spec.logical_slides[0].nodes[1].content
        else {
            unreachable!()
        };
        for index in (0..3).rev() {
            let mut caption = text_node(
                30 + index as u8,
                SemanticRole::Caption,
                SplitPolicy::Never,
                "Identical caption",
            );
            caption.source = children[index].source.clone();
            children.insert(index + 1, caption);
        }
        if !gallery {
            let SemanticContent::Children(children) =
                spec.logical_slides[0].nodes.pop().unwrap().content
            else {
                unreachable!()
            };
            spec.logical_slides[0].nodes.extend(children);
        }
        let mut template = template(5_500_000);
        template.page_size.width = 12_000_000;
        for region in &mut template.regions {
            region.frame.width = 11_000_000;
        }
        template.regions[1].generation_frame = Some(template.regions[1].frame);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty());
        assert_eq!(plan.pages.len(), 1);
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
        (spec, template, plan)
    }

    fn assert_uniform_media(plan: &DeckPlan) {
        let media = fragments(&plan.pages[0])
            .filter_map(|fragment| fragment.media)
            .collect::<Vec<_>>();
        assert_eq!(media.len(), 3);
        for picture in &media[1..] {
            assert!(
                picture
                    .visible_frame
                    .width
                    .abs_diff(media[0].visible_frame.width)
                    <= 2
            );
            assert!(
                picture
                    .visible_frame
                    .height
                    .abs_diff(media[0].visible_frame.height)
                    <= 2
            );
        }
    }

    #[test]
    fn top_level_shared_caption_figures_are_indivisible_or_diagnosed() {
        for split in [SplitPolicy::Never, SplitPolicy::Children] {
            for repetitions in [1, 35, 100] {
                let mut spec = gallery_spec(&[(4_000, 1_000); 2]);
                let figure = &mut spec.logical_slides[0].nodes[1];
                figure.role = SemanticRole::Figure;
                figure.split = split;
                let SemanticContent::Children(children) = &mut figure.content else {
                    unreachable!()
                };
                let mut caption = text_node(
                    20,
                    SemanticRole::Caption,
                    SplitPolicy::Never,
                    &"This caption describes both of the panels. ".repeat(repetitions),
                );
                caption.source = children[1].source.clone();
                children.push(caption);
                let mut template = template(5_500_000);
                template.page_size.width = 12_000_000;
                for region in &mut template.regions {
                    region.frame.width = 11_000_000;
                }
                template.regions[1].generation_frame = Some(template.regions[1].frame);
                let plan = DeckPlanner::default()
                    .plan(&spec, &template, &FontCatalog::default(), &limits())
                    .unwrap();
                if plan.failed_slides.is_empty() {
                    assert_eq!(
                        plan.pages.len(),
                        1,
                        "shared figure split: {split:?}/{repetitions}"
                    );
                    assert_eq!(
                        page_containing(&plan, id(10)),
                        page_containing(&plan, id(20))
                    );
                    assert_eq!(
                        page_containing(&plan, id(11)),
                        page_containing(&plan, id(20))
                    );
                } else {
                    assert_eq!(plan.failed_slides, [spec.logical_slides[0].id]);
                    assert!(plan.pages.is_empty());
                    assert!(
                        plan.diagnostics
                            .iter()
                            .any(|item| item.code == DeckDiagnosticCode::PLAN_ATOMIC_OVERFLOW)
                    );
                }
                assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
            }
        }
    }

    #[test]
    fn a_multipanel_gallery_card_preserves_all_images_with_its_shared_caption() {
        let mut spec = gallery_spec(&[(1_600, 900); 2]);
        let SemanticContent::Children(children) = &mut spec.logical_slides[0].nodes[1].content
        else {
            unreachable!()
        };
        let mut caption = text_node(
            20,
            SemanticRole::Caption,
            SplitPolicy::Never,
            "Shared caption",
        );
        caption.source = children[1].source.clone();
        let mut panels = children.clone();
        panels.push(caption);
        *children = vec![SemanticNode {
            id: id(21),
            source: SourceRange::new("deck.md", 400, 800),
            role: SemanticRole::Figure,
            split: SplitPolicy::Children,
            content: SemanticContent::Children(panels),
        }];
        let template = template(5_500_000);
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty(), "{:?}", plan.diagnostics);
        assert_eq!(plan.pages.len(), 1);
        assert_eq!(
            fragments(&plan.pages[0])
                .filter(|fragment| fragment.media.is_some())
                .count(),
            2
        );
        assert_eq!(
            page_containing(&plan, id(10)),
            page_containing(&plan, id(20))
        );
        assert!(validate_deck_plan(&spec, &template, &plan, &limits()).is_valid());
    }

    #[test]
    fn host_header_advances_determine_wrapping_and_body_clearance() {
        let spec = spec(vec![
            text_node(
                3,
                SemanticRole::Title,
                SplitPolicy::Never,
                "A bold title with wider host glyphs must reserve its actual wrapped line count",
            ),
            text_node(4, SemanticRole::Prose, SplitPolicy::Text, "Body"),
        ]);
        let mut template = template(3_000_000);
        template.regions[0].generation_frame = Some(EmuRect {
            height: 4_000_000,
            ..template.regions[0].frame
        });
        template.regions[0].text_levels[0].bold = Some(true);
        template.regions[0].text_levels[0].latin_typeface = Some("+mj-lt".to_owned());
        template.theme.major_fonts.latin = Some("Host face".to_owned());
        let planner = DeckPlanner::default();
        let fallback = planner
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        let measured = planner
            .plan_with_inline_measurer(
                &spec,
                &template,
                &FontCatalog::default(),
                &limits(),
                Some(&|text, style| {
                    if text == "Body" {
                        assert!(!style.bold);
                    } else {
                        assert!(style.bold);
                        assert_eq!(style.typeface, Some("Host face"));
                    }
                    Some(text.chars().count() as i64 * i64::from(style.font_size) * 127)
                }),
            )
            .unwrap();
        assert!(measured.failed_slides.is_empty());
        let title = &measured.pages[0].regions[0].fragments[0];
        assert!(title.frame.height > fallback.pages[0].regions[0].fragments[0].frame.height);
        let body = measured.pages[0]
            .regions
            .iter()
            .flat_map(|region| &region.fragments)
            .find(|fragment| fragment.source_node_id == id(4))
            .unwrap();
        assert!(body.frame.y >= title.frame.y + title.frame.height);
        assert_ne!(measured.id, fallback.id);
    }

    #[test]
    fn title_shrinks_only_when_generation_bounds_are_exhausted() {
        let spec = spec(vec![text_node(
            3,
            SemanticRole::Title,
            SplitPolicy::Never,
            "First line\nSecond line",
        )]);
        let mut template = template(3_000_000);
        template.regions[0].frame.height = 750_000;
        template.regions[0].minimum_font_size = 2_400;
        let plan = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert!(plan.failed_slides.is_empty());
        let size = plan.pages[0].regions[0].fragments[0].type_choice.font_size;
        assert!((2_400..2_800).contains(&size));
    }

    #[test]
    fn failed_middle_slide_preserves_neighbors_and_recovers_on_edit() {
        let mut spec = spec(vec![text_node(
            3,
            SemanticRole::Title,
            SplitPolicy::Never,
            "Before",
        )]);
        let mut failed = spec.logical_slides[0].clone();
        failed.id = id(8);
        failed.nodes = vec![text_node(
            9,
            SemanticRole::Title,
            SplitPolicy::Never,
            &"Impossible title\n".repeat(100),
        )];
        let mut after = spec.logical_slides[0].clone();
        after.id = id(10);
        after.nodes = vec![text_node(
            11,
            SemanticRole::Title,
            SplitPolicy::Never,
            "After",
        )];
        spec.logical_slides.extend([failed, after]);
        let template = template(3_000_000);
        let planner = DeckPlanner::default();
        let plan = planner
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert_eq!(plan.failed_slides, vec![id(8)]);
        assert_eq!(
            plan.pages
                .iter()
                .map(|page| page.logical_slide_id)
                .collect::<Vec<_>>(),
            vec![spec.logical_slides[0].id, id(10)]
        );
        let mut next = spec.clone();
        next.logical_slides[1].nodes = vec![text_node(
            9,
            SemanticRole::Title,
            SplitPolicy::Never,
            "Repaired",
        )];
        let update = planner
            .replan(
                &spec,
                &plan,
                &next,
                &template,
                &FontCatalog::default(),
                &limits(),
            )
            .unwrap();
        let full = planner
            .plan(&next, &template, &FontCatalog::default(), &limits())
            .unwrap();
        assert_eq!(update.plan, full);
        assert!(full.failed_slides.is_empty());
        assert_eq!(full.pages.len(), 3);
    }

    #[test]
    fn flow_and_candidate_work_are_explicitly_bounded() {
        let mut policy = PlannerPolicy::default();
        policy.limits.max_flow_units = 2;
        let planner = DeckPlanner::new(policy);
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Heading"),
            code_node(4, "one\ntwo\nthree\n"),
        ]);
        let failure = planner
            .plan(
                &spec,
                &template(1_000_000),
                &FontCatalog::default(),
                &limits(),
            )
            .unwrap_err();

        assert_eq!(failure.code, DeckDiagnosticCode::PLAN_WORK_LIMIT);
    }

    #[test]
    fn plan_identity_changes_with_source_template_font_and_policy_mutations() {
        let spec = spec(vec![
            text_node(3, SemanticRole::Title, SplitPolicy::Never, "Heading"),
            text_node(4, SemanticRole::Prose, SplitPolicy::Text, "Body."),
        ]);
        let template = template(1_000_000);
        let baseline = DeckPlanner::default()
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap();

        let mut changed_spec = spec.clone();
        let SemanticContent::Text(text) = &mut changed_spec.logical_slides[0].nodes[1].content
        else {
            unreachable!();
        };
        text.runs[0].text.push_str(" Changed.");
        let source_id = DeckPlanner::default()
            .plan(&changed_spec, &template, &FontCatalog::default(), &limits())
            .unwrap()
            .id;

        let mut changed_template = template.clone();
        changed_template.cache_key[0] ^= 1;
        let template_id = DeckPlanner::default()
            .plan(&spec, &changed_template, &FontCatalog::default(), &limits())
            .unwrap()
            .id;

        let font_id = DeckPlanner::default()
            .plan(
                &spec,
                &template,
                &FontCatalog {
                    identity: [1; 32],
                    ..FontCatalog::default()
                },
                &limits(),
            )
            .unwrap()
            .id;

        let mut policy = PlannerPolicy::default();
        policy.gap += 1;
        let policy_id = DeckPlanner::new(policy)
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap()
            .id;
        let mut crop_policy = PlannerPolicy::default();
        crop_policy.max_cover_crop_per_mille += 1;
        let crop_policy_id = DeckPlanner::new(crop_policy)
            .plan(&spec, &template, &FontCatalog::default(), &limits())
            .unwrap()
            .id;

        assert_ne!(baseline.id, source_id);
        assert_ne!(baseline.id, template_id);
        assert_ne!(baseline.id, font_id);
        assert_ne!(baseline.id, policy_id);
        assert_ne!(baseline.id, crop_policy_id);
    }

    #[test]
    fn incremental_planning_reuses_only_proven_independent_slides() {
        let first_slide = LogicalSlide {
            id: id(2),
            source: SourceRange::new("deck.md", 0, 100),
            kind: LogicalSlideKind::Content,
            hidden: false,
            nodes: vec![
                text_node(3, SemanticRole::Title, SplitPolicy::Never, "First"),
                text_node(4, SemanticRole::Prose, SplitPolicy::Text, "Unchanged."),
            ],
            media_text_relations: Vec::new(),
        };
        let second_slide = LogicalSlide {
            id: id(12),
            source: SourceRange::new("deck.md", 101, 200),
            kind: LogicalSlideKind::Content,
            hidden: false,
            nodes: vec![
                text_node(13, SemanticRole::Title, SplitPolicy::Never, "Second"),
                text_node(14, SemanticRole::Prose, SplitPolicy::Text, "Before."),
            ],
            media_text_relations: Vec::new(),
        };
        let previous_spec = DeckSpec {
            layout: wasmppt_deck::DeckLayoutOptions::default(),
            id: id(1),
            logical_slides: vec![first_slide, second_slide],
            resources: vec![],
        };
        let template = template(1_000_000);
        let planner = DeckPlanner::default();
        let previous_plan = planner
            .plan(
                &previous_spec,
                &template,
                &FontCatalog::default(),
                &limits(),
            )
            .unwrap();
        let first_page_ids = previous_plan
            .pages
            .iter()
            .filter(|page| page.logical_slide_id == id(2))
            .map(|page| page.id)
            .collect::<Vec<_>>();

        let mut next_spec = previous_spec.clone();
        next_spec.id = id(21);
        let SemanticContent::Text(text) = &mut next_spec.logical_slides[1].nodes[1].content else {
            unreachable!();
        };
        text.runs[0].text = "After.".to_owned();
        let update = planner
            .replan(
                &previous_spec,
                &previous_plan,
                &next_spec,
                &template,
                &FontCatalog::default(),
                &limits(),
            )
            .unwrap();

        assert_eq!(update.invalidated_logical_slides, vec![id(12)]);
        assert_eq!(update.reused_pages, first_page_ids.len());
        assert_eq!(
            update
                .plan
                .pages
                .iter()
                .filter(|page| page.logical_slide_id == id(2))
                .map(|page| page.id)
                .collect::<Vec<_>>(),
            first_page_ids
        );
        assert!(validate_deck_plan(&next_spec, &template, &update.plan, &limits()).is_valid());
    }

    proptest! {
        #[test]
        fn arbitrary_code_line_counts_terminate_with_a_valid_plan_or_work_limit(line_count in 1usize..40) {
            let text = (0..line_count).map(|line| format!("line-{line}\n")).collect::<String>();
            let spec = spec(vec![
                text_node(3, SemanticRole::Title, SplitPolicy::Never, "Heading"),
                code_node(4, &text),
            ]);
            let mut policy = PlannerPolicy::default();
            policy.limits.max_flow_units = 128;
            policy.limits.max_candidate_assignments = 64;
            let result = DeckPlanner::new(policy).plan(
                &spec,
                &template(700_000),
                &FontCatalog::default(),
                &limits(),
            );
            match result {
                Ok(plan) => prop_assert!(validate_deck_plan(&spec, &template(700_000), &plan, &limits()).is_valid()),
                Err(failure) => prop_assert_eq!(failure.code, DeckDiagnosticCode::PLAN_WORK_LIMIT),
            }
        }
    }

    pub(super) fn spec(nodes: Vec<SemanticNode>) -> DeckSpec {
        spec_with_resources(nodes, vec![])
    }

    fn spec_with_resources(nodes: Vec<SemanticNode>, resources: Vec<DeckResource>) -> DeckSpec {
        DeckSpec {
            layout: wasmppt_deck::DeckLayoutOptions::default(),
            id: id(1),
            logical_slides: vec![LogicalSlide {
                id: id(2),
                source: SourceRange::new("deck.md", 0, 10_000),
                kind: LogicalSlideKind::Content,
                hidden: false,
                nodes,
                media_text_relations: Vec::new(),
            }],
            resources,
        }
    }

    fn text_node(identity: u8, role: SemanticRole, split: SplitPolicy, text: &str) -> SemanticNode {
        SemanticNode {
            id: id(identity),
            source: range(u32::from(identity) * 10),
            role,
            split,
            content: SemanticContent::Text(RichText {
                runs: vec![RichTextRun {
                    math: None,
                    text: text.to_owned(),
                    marks: TextMarks::default(),
                    hyperlink: None,
                }],
            }),
        }
    }

    fn code_node(identity: u8, code: &str) -> SemanticNode {
        SemanticNode {
            id: id(identity),
            source: range(u32::from(identity) * 10),
            role: SemanticRole::Code,
            split: SplitPolicy::CodeLines,
            content: SemanticContent::Code(wasmppt_deck::CodeContent {
                language: None,
                code: code.to_owned(),
            }),
        }
    }

    fn figure_node(identity: u8, resource: u8, alt_text: &str) -> SemanticNode {
        SemanticNode {
            id: id(identity),
            source: range(u32::from(identity) * 10),
            role: SemanticRole::Figure,
            split: SplitPolicy::Never,
            content: SemanticContent::Image(ImageContent {
                resource_id: id(resource),
                alt_text: alt_text.to_owned(),
            }),
        }
    }

    fn gallery_spec(aspects: &[(u32, u32)]) -> DeckSpec {
        let children = aspects
            .iter()
            .enumerate()
            .map(|(index, _)| {
                let index = u8::try_from(index).unwrap();
                let mut figure = figure_node(10 + index, 100 + index, &format!("photo {index}"));
                figure.source = SourceRange::new(
                    "deck.md",
                    410 + u32::from(index) * 10,
                    419 + u32::from(index) * 10,
                );
                figure
            })
            .collect();
        let resources = aspects
            .iter()
            .enumerate()
            .map(|(index, (width, height))| DeckResource {
                id: id(100 + u8::try_from(index).unwrap()),
                kind: ResourceKind::RasterImage,
                media_type: "image/png".to_owned(),
                bytes: vec![1].into(),
                intrinsic_size: Some(PixelSize {
                    width: *width,
                    height: *height,
                }),
            })
            .collect();
        spec_with_resources(
            vec![
                text_node(3, SemanticRole::Title, SplitPolicy::Never, "Gallery"),
                SemanticNode {
                    id: id(4),
                    source: SourceRange::new("deck.md", 400, 900),
                    role: SemanticRole::Gallery,
                    split: SplitPolicy::Children,
                    content: SemanticContent::Children(children),
                },
            ],
            resources,
        )
    }

    fn single_media_spec(aspect: (u32, u32), copy: Option<&str>) -> DeckSpec {
        let mut spec = spec_with_resources(
            vec![
                text_node(3, SemanticRole::Title, SplitPolicy::Never, "Media"),
                figure_node(4, 90, "measured media"),
            ],
            vec![DeckResource {
                id: id(90),
                kind: ResourceKind::RasterImage,
                media_type: "image/png".to_owned(),
                bytes: vec![1].into(),
                intrinsic_size: Some(PixelSize {
                    width: aspect.0,
                    height: aspect.1,
                }),
            }],
        );
        if let Some(copy) = copy {
            spec.logical_slides[0].nodes.push(text_node(
                5,
                SemanticRole::Prose,
                SplitPolicy::Text,
                copy,
            ));
            spec.logical_slides[0]
                .media_text_relations
                .push(MediaTextRelation {
                    media_node_id: id(4),
                    text_node_id: id(5),
                    proximity: MediaTextProximity::AdjacentBlocks,
                    text_side: MediaTextSide::AfterMedia,
                    explicit_caption: false,
                });
        }
        spec
    }

    pub(super) fn list_node(identity: u8, items: u8) -> SemanticNode {
        let source = range(u32::from(identity) * 10);
        SemanticNode {
            id: id(identity),
            source: source.clone(),
            role: SemanticRole::List,
            split: SplitPolicy::ListItems,
            content: SemanticContent::List(ListContent {
                ordered: false,
                start: 1,
                items: (0..items)
                    .map(|item| ListItem {
                        id: id(100 + item),
                        source: source.clone(),
                        blocks: vec![SemanticNode {
                            id: id(120 + item),
                            source: source.clone(),
                            role: SemanticRole::Prose,
                            split: SplitPolicy::Never,
                            content: SemanticContent::Text(RichText {
                                runs: vec![RichTextRun {
                                    math: None,
                                    text: format!("item {item}"),
                                    marks: TextMarks::default(),
                                    hyperlink: None,
                                }],
                            }),
                        }],
                        children: vec![],
                    })
                    .collect(),
            }),
        }
    }

    pub(crate) fn table_node(identity: u8, rows: u8, header_rows: u32) -> SemanticNode {
        let source = range(u32::from(identity) * 10);
        SemanticNode {
            id: id(identity),
            source: source.clone(),
            role: SemanticRole::Table,
            split: SplitPolicy::TableRows,
            content: SemanticContent::Table(TableContent {
                columns: vec![TableColumn {
                    id: id(40),
                    source: source.clone(),
                    alignment: wasmppt_deck::TableColumnAlignment::Start,
                }],
                header_rows,
                rows: (0..rows)
                    .map(|row| TableRow {
                        id: id(50 + row),
                        source: source.clone(),
                        cells: vec![TableCell {
                            id: id(80 + row),
                            source: source.clone(),
                            content: RichText {
                                runs: vec![RichTextRun {
                                    math: None,
                                    text: format!("row {row}"),
                                    marks: TextMarks::default(),
                                    hyperlink: None,
                                }],
                            },
                        }],
                    })
                    .collect(),
            }),
        }
    }

    pub(super) fn template(body_height: Emu) -> DeckTemplatePlan {
        let layout_id = id(100);
        let title_id = id(101);
        let body_id = id(102);
        DeckTemplatePlan {
            id: id(99),
            template_hash: [7; 32],
            cache_key: [8; 32],
            validator_version: 1,
            compiler_policy: "test".to_owned(),
            page_size: PAGE,
            theme: TemplateTheme::default(),
            layouts: vec![TemplateLayout {
                id: layout_id,
                capability: TemplateLayoutCapability::ContentEnvelope,
                matching_name: "content".to_owned(),
                source_part: "ppt/slideLayouts/slideLayout1.xml".to_owned(),
                master_part: "ppt/slideMasters/slideMaster1.xml".to_owned(),
                region_ids: vec![title_id, body_id],
                asset_ids: vec![],
                background: None,
            }],
            regions: vec![
                TemplateRegion {
                    id: title_id,
                    layout_id,
                    role: RegionRole::Title,
                    placeholder: PlaceholderIdentity {
                        kind: "title".to_owned(),
                        index: 0,
                    },
                    frame: EmuRect {
                        x: 500_000,
                        y: 200_000,
                        width: 9_000_000,
                        height: 700_000,
                    },
                    bleed_frame: None,
                    generation_frame: None,
                    minimum_font_size: 0,
                    generation_style: Default::default(),
                    list_text_levels: Vec::new(),
                    margins: TextMargins::default(),
                    text_levels: vec![text_level(2_800)],
                    accepts: vec![SemanticRole::Title, SemanticRole::Section],
                    required: true,
                },
                TemplateRegion {
                    id: body_id,
                    layout_id,
                    role: RegionRole::Body,
                    placeholder: PlaceholderIdentity {
                        kind: "body".to_owned(),
                        index: 1,
                    },
                    frame: EmuRect {
                        x: 500_000,
                        y: 1_100_000,
                        width: 9_000_000,
                        height: body_height,
                    },
                    bleed_frame: None,
                    generation_frame: None,
                    minimum_font_size: 0,
                    generation_style: Default::default(),
                    list_text_levels: Vec::new(),
                    margins: TextMargins::default(),
                    text_levels: vec![text_level(2_000)],
                    accepts: vec![
                        SemanticRole::Subtitle,
                        SemanticRole::Section,
                        SemanticRole::Prose,
                        SemanticRole::List,
                        SemanticRole::Table,
                        SemanticRole::Code,
                        SemanticRole::Figure,
                        SemanticRole::Caption,
                        SemanticRole::Gallery,
                        SemanticRole::Chart,
                        SemanticRole::Diagram,
                        SemanticRole::DisplayMath,
                        SemanticRole::Quote,
                        SemanticRole::Credit,
                        SemanticRole::Definition,
                        SemanticRole::DefinitionTerm,
                        SemanticRole::DefinitionDescription,
                        SemanticRole::Statement,
                    ],
                    required: true,
                },
            ],
            assets: vec![],
            diagnostics: vec![],
        }
    }

    fn title_template(details_height: Emu) -> DeckTemplatePlan {
        let mut template = template(details_height);
        template.layouts[0].capability = TemplateLayoutCapability::Title;
        template.layouts[0].matching_name = "wasmppt:title-v3".to_owned();
        template.regions[1].role = RegionRole::Subtitle;
        template.regions[1].placeholder.kind = "subTitle".to_owned();
        template.regions[1].accepts = vec![
            SemanticRole::Subtitle,
            SemanticRole::Prose,
            SemanticRole::Credit,
        ];
        template
    }

    /// A template with both a cover (`id(130)`) and the content envelope.
    fn cover_and_content_template(body_height: Emu) -> DeckTemplatePlan {
        let mut template = template(body_height);
        let cover = title_template(2_500_000);
        let cover_regions = cover.regions.iter().map(|region| TemplateRegion {
            id: if region.role == RegionRole::Title {
                id(131)
            } else {
                id(132)
            },
            layout_id: id(130),
            ..region.clone()
        });
        template.regions.extend(cover_regions);
        template.layouts.push(TemplateLayout {
            id: id(130),
            region_ids: vec![id(131), id(132)],
            ..cover.layouts[0].clone()
        });
        template
    }

    fn template_with_statement(body_height: Emu) -> DeckTemplatePlan {
        let mut template = template(body_height);
        template.layouts.push(TemplateLayout {
            id: id(110),
            capability: TemplateLayoutCapability::Statement,
            matching_name: "statement".to_owned(),
            source_part: "ppt/slideLayouts/statement.xml".to_owned(),
            master_part: "ppt/slideMasters/slideMaster1.xml".to_owned(),
            region_ids: vec![id(111)],
            asset_ids: vec![],
            background: None,
        });
        template.regions.push(TemplateRegion {
            id: id(111),
            layout_id: id(110),
            role: RegionRole::Statement,
            placeholder: PlaceholderIdentity {
                kind: "ctrTitle".to_owned(),
                index: 1,
            },
            frame: EmuRect {
                x: 500_000,
                y: 500_000,
                width: 9_000_000,
                height: body_height.min(PAGE.height - 1_000_000),
            },
            bleed_frame: None,
            generation_frame: None,
            minimum_font_size: 0,
            generation_style: Default::default(),
            list_text_levels: Vec::new(),
            margins: TextMargins::default(),
            text_levels: vec![text_level(2_800)],
            accepts: vec![
                SemanticRole::Statement,
                SemanticRole::Quote,
                SemanticRole::DisplayMath,
            ],
            required: true,
        });
        template
    }

    fn text_level(font_size: u32) -> TemplateTextLevel {
        TemplateTextLevel {
            level: 0,
            font_size: Some(font_size),
            ..TemplateTextLevel::default()
        }
    }

    fn limits() -> DeckLimits {
        DeckLimits {
            max_physical_pages: 1_000,
            max_planned_fragments: 10_000,
            ..DeckLimits::default()
        }
    }

    fn page_containing(plan: &DeckPlan, node: StableId) -> StableId {
        plan.pages
            .iter()
            .find(|page| fragments(page).any(|fragment| fragment.source_node_id == node))
            .map(|page| page.id)
            .unwrap()
    }

    fn list_items_by_slot(page: &PhysicalPage, node: StableId) -> Vec<u32> {
        let mut slots = BTreeMap::<u16, u32>::new();
        for region in &page.regions {
            let RegionPlacement::Slot(slot) = region.placement else {
                continue;
            };
            for fragment in &region.fragments {
                if fragment.source_node_id != node {
                    continue;
                }
                if let FragmentSlice::ListItems { start, end } = fragment.slice {
                    *slots.entry(slot).or_default() += end - start;
                }
            }
        }
        slots.into_values().collect()
    }

    fn fragments(page: &PhysicalPage) -> impl Iterator<Item = &PlannedFragment> {
        page.regions
            .iter()
            .flat_map(|region| region.fragments.iter())
    }

    fn range(start: u32) -> SourceRange {
        SourceRange::new("deck.md", start, start + 9)
    }

    fn id(value: u8) -> StableId {
        StableId::from_bytes([value; 16])
    }
}
