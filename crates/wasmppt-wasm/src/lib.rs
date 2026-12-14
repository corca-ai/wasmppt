//! Narrow WebAssembly boundary for the host-agnostic `wasmppt` core.

mod deck_api;

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use js_sys::{Array, Error as JavaScriptError, Object, Reflect};
use wasm_bindgen::prelude::*;
use wasmppt_deck::{
    DeckDiagnostic, DeckLimits, DeckPlan, DeckSpec, DiagnosticSeverity, SemanticContent,
    SemanticNode, SourceRange, StableId,
};
use wasmppt_deck_compose::{ComposeLimits, DeckComposer, PresentationOverlay, planned_shapes};
use wasmppt_deck_layout::{DeckPlanner, FontCatalog, IncrementalPlanUpdate, PlanError};
use wasmppt_deck_template::ThemeTemplateCompiler;
use wasmppt_display::{DisplayList, SemanticSource};
use wasmppt_layout::{LayoutError, LayoutErrorCode, PresentationDocument};
use wasmppt_opc::{
    Error as OpcError, ErrorCode as OpcErrorCode, OverlayCursor, PackageLimits, PackagePartSource,
    ZipArchive,
};
use wasmppt_template::{
    BindingDiagnostic, BindingDiagnosticCode, BindingKind, BindingSource, CompileError,
    CompileErrorCode, CompilerOptions, GenerateError, GenerateErrorCode, GenerationCursor,
    InjectionData, LiveSession, LiveSessionUpdate, MacroPolicy, PreparedTemplate, TemplateCompiler,
    TemplatePlan,
};

const SESSION_SCENE_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// Returns the engine package version embedded in the Wasm module.
#[wasm_bindgen]
pub fn engine_version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}

/// Resolve one slide to the compact backend-neutral display-list wire format.
#[wasm_bindgen]
pub fn resolve_display_list(presentation: &[u8], slide_index: u32) -> Result<Vec<u8>, JsValue> {
    let deck = PresentationDocument::open(presentation.to_vec()).map_err(layout_error)?;
    let resolved = deck
        .resolve_slide(slide_index as usize)
        .map_err(layout_error)?;
    Ok(DisplayList::from_resolve(&resolved).encode())
}

/// Stable signature used to compare native and Wasm display-list structure.
#[wasm_bindgen]
pub fn display_list_signature(presentation: &[u8], slide_index: u32) -> Result<String, JsValue> {
    let deck = PresentationDocument::open(presentation.to_vec()).map_err(layout_error)?;
    let resolved = deck
        .resolve_slide(slide_index as usize)
        .map_err(layout_error)?;
    Ok(format!(
        "{:016x}",
        DisplayList::from_resolve(&resolved).structural_signature()
    ))
}

/// Runtime-independent capabilities. Correctness always uses the scalar path.
#[wasm_bindgen]
pub struct EngineCapabilities {
    simd: bool,
    threads: bool,
}

#[wasm_bindgen]
impl EngineCapabilities {
    #[wasm_bindgen(getter)]
    pub fn simd(&self) -> bool {
        self.simd
    }

    #[wasm_bindgen(getter)]
    pub fn threads(&self) -> bool {
        self.threads
    }
}

/// Instance-local handle table. No request or document state is process-global.
#[wasm_bindgen]
pub struct WasmpptEngine {
    next_handle: u32,
    templates: HashMap<u32, Arc<PreparedRecord>>,
    presentations: HashMap<u32, PresentationDocument>,
    live_sessions: HashMap<u32, LiveSessionRecord>,
    deck_templates: HashMap<u32, Arc<DeckTemplateRecord>>,
    deck_sessions: HashMap<u32, DeckSessionRecord>,
    generations: HashMap<u32, GenerationRecord>,
    deck_inputs: deck_api::DeckInputs,
}

#[derive(Debug)]
struct PreparedRecord {
    template: Arc<PreparedTemplate>,
    diagnostics: Vec<BindingDiagnostic>,
}

#[derive(Debug)]
struct LiveSessionRecord {
    session: LiveSession,
    document: PresentationDocument,
    scenes: SceneCache,
}

#[derive(Debug)]
struct DeckTemplateRecord {
    bytes: Arc<[u8]>,
    plan: Arc<wasmppt_deck::DeckTemplatePlan>,
    cacheable: bool,
}

#[derive(Debug)]
struct DeckSessionRecord {
    revision: u32,
    template: Arc<DeckTemplateRecord>,
    spec: DeckSpec,
    plan: DeckPlan,
    overlay: PresentationOverlay,
    document: PresentationDocument,
    scenes: SceneCache,
    fonts: FontCatalog,
    retained_weight: usize,
}

enum GenerationRecord {
    Template(GenerationCursor),
    Deck(OverlayCursor),
}

#[derive(Clone, Debug)]
struct SceneCache {
    maximum_bytes: usize,
    resident_bytes: usize,
    peak_bytes: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
    entries: HashMap<(u32, [u8; 32]), Arc<[u8]>>,
    order: VecDeque<(u32, [u8; 32])>,
}

impl Default for WasmpptEngine {
    fn default() -> Self {
        Self {
            next_handle: 1,
            templates: HashMap::new(),
            presentations: HashMap::new(),
            live_sessions: HashMap::new(),
            deck_templates: HashMap::new(),
            deck_sessions: HashMap::new(),
            generations: HashMap::new(),
            deck_inputs: deck_api::DeckInputs::default(),
        }
    }
}

#[wasm_bindgen]
impl WasmpptEngine {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self::default()
    }

    /// Report optional acceleration detected by the JavaScript adapter.
    ///
    /// The current baseline artifact intentionally reports scalar-only support.
    pub fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities {
            simd: false,
            threads: false,
        }
    }

    /// Compile an immutable template and return an opaque instance-local handle.
    pub fn prepare(&mut self, template: &[u8]) -> Result<u32, JsValue> {
        self.prepare_default(template)
    }

    /// Compile with explicit stable v2 option tags.
    pub fn prepare_with_options(
        &mut self,
        template: &[u8],
        macro_policy: u8,
        allow_visible_tokens: bool,
    ) -> Result<u32, JsValue> {
        let options = CompilerOptions {
            macro_policy: decode_macro_policy(macro_policy)?,
            allow_visible_tokens,
        };
        self.compile_template(template, options)
    }

    /// Restore a previously compiled plan after verifying its source identity.
    pub fn prepare_with_plan(&mut self, template: &[u8], plan: &[u8]) -> Result<u32, JsValue> {
        let bytes: Arc<[u8]> = template.to_vec().into();
        let plan =
            TemplatePlan::decode(plan).map_err(|error| coded_error("WasmpptPlanError", error))?;
        let prepared = PreparedTemplate::new(bytes, plan).map_err(generate_error)?;
        let handle = self.allocate_handle()?;
        self.templates.insert(
            handle,
            Arc::new(PreparedRecord {
                template: Arc::new(prepared),
                diagnostics: Vec::new(),
            }),
        );
        Ok(handle)
    }

    pub fn prepared_weight(&self, handle: u32) -> Result<u64, JsValue> {
        Ok(self.template(handle)?.estimated_resident_bytes())
    }

    pub fn prepared_plan(&self, handle: u32) -> Result<Vec<u8>, JsValue> {
        Ok(self.template_record(handle)?.template.plan().encode())
    }

    /// Return compact binding tuples: id, kind, part, source, shape ID, shape name.
    pub fn prepared_bindings(&self, handle: u32) -> Result<Array, JsValue> {
        let output = Array::new();
        for binding in &self.template_record(handle)?.template.plan().bindings {
            let row = Array::new();
            row.push(&binding.id.clone().into());
            row.push(&binding_kind_name(binding.kind).into());
            row.push(&binding.part_name.clone().into());
            row.push(&binding_source_name(binding.source).into());
            row.push(&binding.shape_id.map(JsValue::from).unwrap_or(JsValue::NULL));
            row.push(
                &binding
                    .shape_name
                    .clone()
                    .map(JsValue::from)
                    .unwrap_or(JsValue::NULL),
            );
            output.push(&row);
        }
        Ok(output)
    }

    /// Return compact diagnostic tuples: code, binding ID, part, message.
    pub fn prepared_diagnostics(&self, handle: u32) -> Result<Array, JsValue> {
        let output = Array::new();
        for diagnostic in &self.template_record(handle)?.diagnostics {
            let row = Array::new();
            row.push(&binding_diagnostic_name(diagnostic.code).into());
            row.push(
                &diagnostic
                    .binding_id
                    .clone()
                    .map(JsValue::from)
                    .unwrap_or(JsValue::NULL),
            );
            row.push(
                &diagnostic
                    .part_name
                    .clone()
                    .map(JsValue::from)
                    .unwrap_or(JsValue::NULL),
            );
            row.push(&diagnostic.message.clone().into());
            output.push(&row);
        }
        Ok(output)
    }

    /// Index a presentation once and retain its compressed package behind an opaque handle.
    pub fn open_presentation(&mut self, presentation: &[u8]) -> Result<u32, JsValue> {
        let deck = PresentationDocument::open(presentation.to_vec()).map_err(layout_error)?;
        let handle = self.allocate_handle()?;
        self.presentations.insert(handle, deck);
        Ok(handle)
    }

    pub fn presentation_slide_count(&self, handle: u32) -> Result<u32, JsValue> {
        u32::try_from(self.presentation(handle)?.slide_count())
            .map_err(|_| coded_error("WasmpptLimitError", "slide count exceeds u32"))
    }

    /// Resolve exactly one requested slide to the compact display-list wire format.
    pub fn resolve_presentation_slide(
        &self,
        presentation_handle: u32,
        slide_index: u32,
    ) -> Result<Vec<u8>, JsValue> {
        let resolved = self
            .presentation(presentation_handle)?
            .resolve_slide(slide_index as usize)
            .map_err(layout_error)?;
        Ok(DisplayList::from_resolve(&resolved).encode())
    }

    /// Read one display-list resource without eagerly decoding unrelated media.
    pub fn presentation_resource(
        &self,
        presentation_handle: u32,
        part_name: &str,
    ) -> Result<Vec<u8>, JsValue> {
        self.presentation(presentation_handle)?
            .read_part(part_name)
            .map_err(layout_error)
    }

    /// Create a revision-zero live session from one prepared template and complete
    /// initial generation data. The logical package is opened directly, without a
    /// generated PPTX buffer.
    pub fn create_live_session_payload(
        &mut self,
        template_handle: u32,
        payload: &[u8],
    ) -> Result<u32, JsValue> {
        let data = InjectionData::decode(payload)
            .map_err(|error| coded_error("WasmpptPayloadError", error))?;
        let prepared = self.template_record(template_handle)?.template.clone();
        let session = prepared.start_live_session(data).map_err(generate_error)?;
        let document =
            PresentationDocument::open_source(session.overlay()).map_err(layout_error)?;
        let handle = self.allocate_handle()?;
        self.live_sessions.insert(
            handle,
            LiveSessionRecord {
                session,
                document,
                scenes: SceneCache::new(SESSION_SCENE_CACHE_BYTES),
            },
        );
        Ok(handle)
    }

    pub fn live_session_revision(&self, handle: u32) -> Result<u32, JsValue> {
        Ok(self.live_session(handle)?.session.revision())
    }

    pub fn live_session_slide_count(&self, handle: u32) -> Result<u32, JsValue> {
        u32::try_from(self.live_session(handle)?.document.slide_count())
            .map_err(|_| coded_error("WasmpptLimitError", "slide count exceeds u32"))
    }

    /// Atomically apply a partial WPPD payload and return compact revision metadata.
    pub fn apply_live_session_payload(
        &mut self,
        handle: u32,
        expected_revision: u32,
        next_revision: u32,
        payload: &[u8],
    ) -> Result<Array, JsValue> {
        let delta = InjectionData::decode(payload)
            .map_err(|error| coded_error("WasmpptPayloadError", error))?;
        let record = self.live_session_mut(handle)?;
        let old_count = record.document.slide_count();
        let old_slide_parts = record
            .document
            .slide_part_names()
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let mut candidate_document = None;
        let update = record
            .session
            .apply_delta_validated(
                expected_revision,
                next_revision,
                delta,
                |source, changed| {
                    let document = if changed {
                        PresentationDocument::open_source(source)
                            .map_err(|error| error.to_string())?
                    } else {
                        record.document.with_compatible_source(source)
                    };
                    candidate_document = Some(document);
                    Ok(())
                },
            )
            .map_err(generate_error)?;
        let old_invalidated = record
            .document
            .invalidated_slides_for_parts(update.changed_parts.iter().map(String::as_str));
        let next_document =
            candidate_document.expect("successful live overlay validation produces a document");
        let new_count = next_document.slide_count();
        let mut invalidated = old_invalidated;
        invalidated.extend(
            next_document
                .invalidated_slides_for_parts(update.changed_parts.iter().map(String::as_str)),
        );
        invalidated.sort_unstable();
        invalidated.dedup();
        let full_fallback = old_count != new_count
            || old_slide_parts
                != next_document
                    .slide_part_names()
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
        if full_fallback {
            invalidated = (0..new_count).collect();
        }
        record.document = next_document;
        Ok(live_update_array(
            &update,
            full_fallback,
            new_count,
            &invalidated,
        ))
    }

    pub fn resolve_live_session_slide(
        &mut self,
        handle: u32,
        revision: u32,
        slide_index: u32,
    ) -> Result<Vec<u8>, JsValue> {
        let record = self.live_session_mut(handle)?;
        require_revision(record, revision)?;
        let fingerprint = record
            .document
            .slide_dependency_fingerprint(slide_index as usize)
            .map_err(layout_error)?;
        if let Some(bytes) = record.scenes.get((slide_index, fingerprint)) {
            return Ok(bytes);
        }
        let resolved = record
            .document
            .resolve_slide(slide_index as usize)
            .map_err(layout_error)?;
        let bytes = DisplayList::from_resolve(&resolved).encode();
        record
            .scenes
            .insert((slide_index, fingerprint), bytes.clone());
        Ok(bytes)
    }

    pub fn live_session_slide_fingerprint(
        &self,
        handle: u32,
        revision: u32,
        slide_index: u32,
    ) -> Result<String, JsValue> {
        let record = self.live_session(handle)?;
        require_revision(record, revision)?;
        record
            .document
            .slide_dependency_fingerprint(slide_index as usize)
            .map(fingerprint_hex)
            .map_err(layout_error)
    }

    pub fn live_session_resource(
        &self,
        handle: u32,
        revision: u32,
        part_name: &str,
    ) -> Result<Vec<u8>, JsValue> {
        let record = self.live_session(handle)?;
        require_revision(record, revision)?;
        record.document.read_part(part_name).map_err(layout_error)
    }

    pub fn live_session_resource_fingerprint(
        &self,
        handle: u32,
        revision: u32,
        part_name: &str,
    ) -> Result<String, JsValue> {
        let record = self.live_session(handle)?;
        require_revision(record, revision)?;
        record
            .document
            .part_fingerprint(part_name)
            .map(fingerprint_hex)
            .map_err(layout_error)
    }

    pub fn start_live_session_generation(
        &mut self,
        handle: u32,
        revision: u32,
    ) -> Result<u32, JsValue> {
        let cursor = {
            let record = self.live_session(handle)?;
            require_revision(record, revision)?;
            record.session.generation_cursor()
        };
        let generation_handle = self.allocate_handle()?;
        self.generations
            .insert(generation_handle, GenerationRecord::Template(cursor));
        Ok(generation_handle)
    }

    pub fn live_session_cache_telemetry(&self, handle: u32) -> Result<Array, JsValue> {
        let cache = &self.live_session(handle)?.scenes;
        let output = Array::new();
        for value in [
            cache.resident_bytes as u64,
            cache.peak_bytes as u64,
            cache.entries.len() as u64,
            cache.hits,
            cache.misses,
            cache.evictions,
        ] {
            output.push(&JsValue::from_f64(value as f64));
        }
        Ok(output)
    }

    /// Compile a Cortex Theme Starter POTX into a reusable host-neutral deck template plan.
    pub fn prepare_deck_template(&mut self, template: &[u8]) -> Result<u32, JsValue> {
        let bytes: Arc<[u8]> = template.to_vec().into();
        let compiled = ThemeTemplateCompiler::new(PackageLimits::default())
            .compile(bytes.clone())
            .map_err(|error| coded_error("WasmpptDeckTemplateError", error))?;
        self.insert_deck_template(bytes, compiled.plan, compiled.cacheable)
    }

    /// Restore a compiled deck template plan after verifying its exact POTX identity.
    pub fn prepare_deck_template_with_plan(
        &mut self,
        template: &[u8],
        plan: &[u8],
    ) -> Result<u32, JsValue> {
        let bytes: Arc<[u8]> = template.to_vec().into();
        let limits = DeckLimits::default();
        let plan = wasmppt_deck::DeckTemplatePlan::decode(plan, &limits)
            .map_err(|error| coded_error("WasmpptDeckPlanError", error))?;
        let compiled = ThemeTemplateCompiler::new(PackageLimits::default())
            .compile(bytes.clone())
            .map_err(|error| coded_error("WasmpptDeckTemplateError", error))?;
        if compiled.plan.id != plan.id || compiled.plan.cache_key != plan.cache_key {
            return Err(coded_error(
                "WasmpptDeckPlanError",
                "deck template plan does not match the supplied POTX",
            ));
        }
        self.insert_deck_template(bytes, plan, compiled.cacheable)
    }

    pub fn deck_template_plan(&self, handle: u32) -> Result<Vec<u8>, JsValue> {
        self.deck_template(handle)?
            .plan
            .encode(&DeckLimits::default())
            .map_err(|error| coded_error("WasmpptDeckPlanError", error))
    }

    pub fn deck_template_cacheable(&self, handle: u32) -> Result<bool, JsValue> {
        Ok(self.deck_template(handle)?.cacheable)
    }

    /// Create revision zero by planning and composing one complete WDSF deck specification.
    pub fn create_deck_session(
        &mut self,
        template_handle: u32,
        spec: &[u8],
    ) -> Result<u32, JsValue> {
        let limits = DeckLimits::default();
        let spec = DeckSpec::decode(spec, &limits)
            .map_err(|error| coded_error("WasmpptDeckSpecError", error))?;
        let template = self.deck_template_record(template_handle)?.clone();
        let plan = DeckPlanner::default()
            .plan(&spec, &template.plan, &FontCatalog::default(), &limits)
            .map_err(deck_layout_error)?;
        self.insert_deck_session(template, spec, plan)
    }

    /// Create revision zero from an externally cached WDPL plan after full validation.
    pub fn create_deck_session_with_plan(
        &mut self,
        template_handle: u32,
        spec: &[u8],
        plan: &[u8],
    ) -> Result<u32, JsValue> {
        let limits = DeckLimits::default();
        let spec = DeckSpec::decode(spec, &limits)
            .map_err(|error| coded_error("WasmpptDeckSpecError", error))?;
        let plan = DeckPlan::decode(plan, &limits)
            .map_err(|error| coded_error("WasmpptDeckPlanError", error))?;
        let template = self.deck_template_record(template_handle)?.clone();
        self.insert_deck_session(template, spec, plan)
    }

    pub fn deck_session_revision(&self, handle: u32) -> Result<u32, JsValue> {
        Ok(self.deck_session(handle)?.revision)
    }

    pub fn deck_session_plan(&self, handle: u32, revision: u32) -> Result<Vec<u8>, JsValue> {
        let record = self.deck_session(handle)?;
        require_deck_revision(record, revision)?;
        record
            .plan
            .encode(&DeckLimits::default())
            .map_err(|error| coded_error("WasmpptDeckPlanError", error))
    }

    /// Lossless planner diagnostics owned by the exact session revision.
    pub fn deck_session_diagnostics(&self, handle: u32, revision: u32) -> Result<Array, JsValue> {
        let record = self.deck_session(handle)?;
        require_deck_revision(record, revision)?;
        Ok(deck_diagnostics_array(&record.plan.diagnostics))
    }

    pub fn deck_session_slide_count(&self, handle: u32) -> Result<u32, JsValue> {
        u32::try_from(self.deck_session(handle)?.plan.pages.len())
            .map_err(|_| coded_error("WasmpptLimitError", "slide count exceeds u32"))
    }

    /// Authoring indices include hidden pages; presentable indices never do.
    pub fn deck_session_presentable_slides(&self, handle: u32) -> Result<Array, JsValue> {
        let output = Array::new();
        for (index, page) in self.deck_session(handle)?.plan.pages.iter().enumerate() {
            if !page.hidden {
                output.push(&JsValue::from(index as u32));
            }
        }
        Ok(output)
    }

    /// Stable physical-page metadata from the exact plan owned by this revision.
    pub fn deck_session_slide_metadata(
        &self,
        handle: u32,
        revision: u32,
        slide_index: u32,
    ) -> Result<Array, JsValue> {
        let record = self.deck_session(handle)?;
        require_deck_revision(record, revision)?;
        let page = record.plan.pages.get(slide_index as usize).ok_or_else(|| {
            coded_error("WasmpptDeckPlanError", "deck slide index is out of bounds")
        })?;
        let output = Array::new();
        output.push(&JsValue::from(page.id.to_string()));
        output.push(&JsValue::from(page.logical_slide_id.to_string()));
        output.push(&JsValue::from(page.hidden));
        output.push(&JsValue::from(page.continuation.ordinal));
        output.push(&JsValue::from(page.continuation.total));
        output.push(
            &page
                .continuation
                .label
                .as_deref()
                .map_or(JsValue::NULL, JsValue::from),
        );
        Ok(output)
    }

    /// Atomically decode, incrementally replan, compose, and publish one complete WDSF revision.
    pub fn apply_deck_session_spec(
        &mut self,
        handle: u32,
        expected_revision: u32,
        next_revision: u32,
        spec: &[u8],
    ) -> Result<Array, JsValue> {
        if next_revision
            != expected_revision.checked_add(1).ok_or_else(|| {
                coded_error("WasmpptRevisionError", "deck session revision is exhausted")
            })?
        {
            return Err(coded_error(
                "WasmpptRevisionError",
                "deck session revisions must increase by exactly one",
            ));
        }
        let limits = DeckLimits::default();
        let next_spec = DeckSpec::decode(spec, &limits)
            .map_err(|error| coded_error("WasmpptDeckSpecError", error))?;
        let record = self.deck_session(handle)?;
        require_deck_revision(record, expected_revision)?;
        let update = DeckPlanner::default()
            .replan(
                &record.spec,
                &record.plan,
                &next_spec,
                &record.template.plan,
                &FontCatalog::default(),
                &limits,
            )
            .map_err(deck_layout_error)?;
        self.publish_deck_revision(handle, next_revision, next_spec, update)
    }

    pub fn resolve_deck_session_slide(
        &mut self,
        handle: u32,
        revision: u32,
        slide_index: u32,
    ) -> Result<Vec<u8>, JsValue> {
        let record = self.deck_session_mut(handle)?;
        require_deck_revision(record, revision)?;
        let fingerprint = deck_api::scene_fingerprint(record, slide_index as usize)?;
        if let Some(bytes) = record.scenes.get((slide_index, fingerprint)) {
            return Ok(bytes);
        }
        let resolved = record
            .document
            .resolve_slide(slide_index as usize)
            .map_err(layout_error)?;
        let page = record.plan.pages.get(slide_index as usize).ok_or_else(|| {
            coded_error("WasmpptDeckPlanError", "deck slide index is out of bounds")
        })?;
        let mut display = DisplayList::from_resolve(&resolved);
        annotate_deck_semantics(&mut display, page, &record.spec).map_err(|()| {
            coded_error(
                "WasmpptDeckGeometryError",
                "composed display-list shape does not match its planned frame",
            )
        })?;
        let bytes = display.encode();
        record
            .scenes
            .insert((slide_index, fingerprint), bytes.clone());
        Ok(bytes)
    }

    pub fn deck_session_slide_fingerprint(
        &self,
        handle: u32,
        revision: u32,
        slide_index: u32,
    ) -> Result<String, JsValue> {
        let record = self.deck_session(handle)?;
        require_deck_revision(record, revision)?;
        deck_api::scene_fingerprint(record, slide_index as usize).map(fingerprint_hex)
    }

    pub fn deck_session_resource(
        &self,
        handle: u32,
        revision: u32,
        part_name: &str,
    ) -> Result<Vec<u8>, JsValue> {
        let record = self.deck_session(handle)?;
        require_deck_revision(record, revision)?;
        record.document.read_part(part_name).map_err(layout_error)
    }

    pub fn deck_session_resource_fingerprint(
        &self,
        handle: u32,
        revision: u32,
        part_name: &str,
    ) -> Result<String, JsValue> {
        let record = self.deck_session(handle)?;
        require_deck_revision(record, revision)?;
        record
            .document
            .part_fingerprint(part_name)
            .map(fingerprint_hex)
            .map_err(layout_error)
    }

    /// Export from the exact immutable overlay used by this preview revision.
    pub fn start_deck_session_generation(
        &mut self,
        handle: u32,
        revision: u32,
    ) -> Result<u32, JsValue> {
        let cursor = {
            let record = self.deck_session(handle)?;
            require_deck_revision(record, revision)?;
            if !record.plan.failed_slides.is_empty() {
                return Err(coded_error(
                    "WasmpptDeckPlanError",
                    "cannot export a deck with failed logical slides",
                ));
            }
            record.overlay.generation_cursor()
        };
        let generation_handle = self.allocate_handle()?;
        self.generations
            .insert(generation_handle, GenerationRecord::Deck(cursor));
        Ok(generation_handle)
    }

    pub fn deck_session_cache_telemetry(&self, handle: u32) -> Result<Array, JsValue> {
        Ok(cache_telemetry_array(&self.deck_session(handle)?.scenes))
    }

    /// Text-only compatibility entry point returning a pull cursor handle.
    pub fn generate_text(
        &mut self,
        template_handle: u32,
        ids: &Array,
        values: &Array,
    ) -> Result<u32, JsError> {
        if ids.length() != values.length() {
            return Err(JsError::new(
                "binding IDs and values have different lengths",
            ));
        }
        let mut data = InjectionData::new();
        for index in 0..ids.length() {
            let id = ids
                .get(index)
                .as_string()
                .ok_or_else(|| JsError::new("binding ID is not a string"))?;
            let value = values
                .get(index)
                .as_string()
                .ok_or_else(|| JsError::new("binding value is not a string"))?;
            data.insert_text(id, value);
        }
        self.start_generation(template_handle, &data)
            .map_err(js_value_as_js_error)
    }

    /// Generate from the versioned binary structured-injection payload.
    pub fn start_generation_payload(
        &mut self,
        template_handle: u32,
        payload: &[u8],
    ) -> Result<u32, JsValue> {
        let data = InjectionData::decode(payload)
            .map_err(|error| coded_error("WasmpptPayloadError", error))?;
        self.start_generation(template_handle, &data)
    }

    pub fn generation_pull(
        &mut self,
        generation_handle: u32,
        maximum_bytes: u32,
    ) -> Result<Vec<u8>, JsValue> {
        match self
            .generations
            .get_mut(&generation_handle)
            .ok_or_else(|| coded_error("WasmpptHandleError", "unknown generation handle"))?
        {
            GenerationRecord::Template(cursor) => {
                cursor.pull(maximum_bytes as usize).map_err(generate_error)
            }
            GenerationRecord::Deck(cursor) => {
                cursor.pull(maximum_bytes as usize).map_err(opc_error)
            }
        }
    }

    pub fn generation_done(&self, generation_handle: u32) -> Result<bool, JsValue> {
        Ok(
            match self
                .generations
                .get(&generation_handle)
                .ok_or_else(|| coded_error("WasmpptHandleError", "unknown generation handle"))?
            {
                GenerationRecord::Template(cursor) => cursor.is_done(),
                GenerationRecord::Deck(cursor) => cursor.is_done(),
            },
        )
    }

    pub fn release_template(&mut self, handle: u32) -> bool {
        self.templates.remove(&handle).is_some()
    }

    pub fn release_presentation(&mut self, handle: u32) -> bool {
        self.presentations.remove(&handle).is_some()
    }

    pub fn release_live_session(&mut self, handle: u32) -> bool {
        self.live_sessions.remove(&handle).is_some()
    }

    pub fn release_deck_template(&mut self, handle: u32) -> bool {
        self.deck_templates.remove(&handle).is_some()
    }

    pub fn release_deck_session(&mut self, handle: u32) -> bool {
        self.deck_sessions.remove(&handle).is_some()
    }

    pub fn release_generation(&mut self, handle: u32) -> bool {
        self.generations.remove(&handle).is_some()
    }
}

impl WasmpptEngine {
    fn allocate_handle(&mut self) -> Result<u32, JsValue> {
        for _ in 0..u32::MAX {
            let handle = self.next_handle;
            self.next_handle = self.next_handle.wrapping_add(1).max(1);
            if !self.templates.contains_key(&handle)
                && !self.presentations.contains_key(&handle)
                && !self.live_sessions.contains_key(&handle)
                && !self.deck_templates.contains_key(&handle)
                && !self.deck_sessions.contains_key(&handle)
                && !self.generations.contains_key(&handle)
                && !self.deck_inputs.contains(handle)
            {
                return Ok(handle);
            }
        }
        Err(coded_error(
            "WasmpptHandleSpaceError",
            "opaque handle space is exhausted",
        ))
    }

    fn template(&self, handle: u32) -> Result<&PreparedTemplate, JsValue> {
        self.templates
            .get(&handle)
            .map(|record| record.template.as_ref())
            .ok_or_else(|| coded_error("WasmpptHandleError", "unknown template handle"))
    }

    fn template_record(&self, handle: u32) -> Result<&PreparedRecord, JsValue> {
        self.templates
            .get(&handle)
            .map(Arc::as_ref)
            .ok_or_else(|| coded_error("WasmpptHandleError", "unknown template handle"))
    }

    fn prepare_default(&mut self, template: &[u8]) -> Result<u32, JsValue> {
        self.compile_template(template, CompilerOptions::default())
    }

    fn compile_template(
        &mut self,
        template: &[u8],
        options: CompilerOptions,
    ) -> Result<u32, JsValue> {
        let bytes: Arc<[u8]> = template.to_vec().into();
        let archive = ZipArchive::from_bytes(bytes.clone()).map_err(opc_error)?;
        let compiled = TemplateCompiler::new(options)
            .compile(&archive)
            .map_err(compile_error)?;
        let prepared = PreparedTemplate::new(bytes, compiled.plan).map_err(generate_error)?;
        let handle = self.allocate_handle()?;
        self.templates.insert(
            handle,
            Arc::new(PreparedRecord {
                template: Arc::new(prepared),
                diagnostics: compiled.diagnostics,
            }),
        );
        Ok(handle)
    }

    fn start_generation(
        &mut self,
        template_handle: u32,
        data: &InjectionData,
    ) -> Result<u32, JsValue> {
        let cursor = self
            .template_record(template_handle)?
            .template
            .generate_cursor(data)
            .map_err(generate_error)?;
        let handle = self.allocate_handle()?;
        self.generations
            .insert(handle, GenerationRecord::Template(cursor));
        Ok(handle)
    }

    fn insert_deck_template(
        &mut self,
        bytes: Arc<[u8]>,
        plan: wasmppt_deck::DeckTemplatePlan,
        cacheable: bool,
    ) -> Result<u32, JsValue> {
        self.check_deck_capacity(bytes.len())?;
        let handle = self.allocate_handle()?;
        self.deck_templates.insert(
            handle,
            Arc::new(DeckTemplateRecord {
                bytes,
                plan: Arc::new(plan),
                cacheable,
            }),
        );
        Ok(handle)
    }

    fn insert_deck_session(
        &mut self,
        template: Arc<DeckTemplateRecord>,
        spec: DeckSpec,
        plan: DeckPlan,
    ) -> Result<u32, JsValue> {
        let overlay = DeckComposer
            .compose(
                template.bytes.clone(),
                &spec,
                &template.plan,
                &plan,
                &DeckLimits::default(),
                &ComposeLimits::default(),
            )
            .map_err(|error| coded_error("WasmpptDeckComposeError", error))?;
        let document =
            PresentationDocument::open_source(Arc::new(overlay.clone())).map_err(layout_error)?;
        let handle = self.allocate_handle()?;
        self.deck_sessions.insert(
            handle,
            DeckSessionRecord {
                revision: 0,
                template,
                spec,
                plan,
                overlay,
                document,
                scenes: SceneCache::new(SESSION_SCENE_CACHE_BYTES),
                fonts: FontCatalog::default(),
                retained_weight: 0,
            },
        );
        Ok(handle)
    }

    fn publish_deck_revision(
        &mut self,
        handle: u32,
        next_revision: u32,
        next_spec: DeckSpec,
        update: IncrementalPlanUpdate,
    ) -> Result<Array, JsValue> {
        let record = self.deck_session(handle)?;
        let overlay = DeckComposer
            .compose(
                record.template.bytes.clone(),
                &next_spec,
                &record.template.plan,
                &update.plan,
                &DeckLimits::default(),
                &ComposeLimits::default(),
            )
            .map_err(|error| coded_error("WasmpptDeckComposeError", error))?;
        let changed_parts = overlay.changed_parts_since(&record.overlay);
        let full_fallback = record.plan.pages.len() != update.plan.pages.len();
        let document = open_deck_revision_document(
            &record.document,
            &record.overlay,
            &overlay,
            &changed_parts,
            full_fallback,
        )?;
        let invalidated_ids = update
            .invalidated_pages
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        let invalidated_slides = if full_fallback {
            (0..update.plan.pages.len()).collect::<Vec<_>>()
        } else {
            update
                .plan
                .pages
                .iter()
                .enumerate()
                .filter_map(|(index, page)| {
                    (invalidated_ids.contains(&page.id) || record.plan.pages[index].id != page.id)
                        .then_some(index)
                })
                .collect::<Vec<_>>()
        };
        let metadata = deck_update_array(
            next_revision,
            &update,
            &invalidated_slides,
            &changed_parts,
            full_fallback,
            overlay.stats(),
        );
        let record = self.deck_session_mut(handle)?;
        record.revision = next_revision;
        record.spec = next_spec;
        record.plan = update.plan;
        record.overlay = overlay;
        record.document = document;
        if full_fallback {
            record.scenes = SceneCache::new(SESSION_SCENE_CACHE_BYTES);
        }
        Ok(metadata)
    }

    fn presentation(&self, handle: u32) -> Result<&PresentationDocument, JsValue> {
        self.presentations
            .get(&handle)
            .ok_or_else(|| coded_error("WasmpptHandleError", "unknown presentation handle"))
    }

    fn live_session(&self, handle: u32) -> Result<&LiveSessionRecord, JsValue> {
        self.live_sessions
            .get(&handle)
            .ok_or_else(|| coded_error("WasmpptHandleError", "unknown live session handle"))
    }

    fn live_session_mut(&mut self, handle: u32) -> Result<&mut LiveSessionRecord, JsValue> {
        self.live_sessions
            .get_mut(&handle)
            .ok_or_else(|| coded_error("WasmpptHandleError", "unknown live session handle"))
    }

    fn deck_template_record(&self, handle: u32) -> Result<&Arc<DeckTemplateRecord>, JsValue> {
        self.deck_templates
            .get(&handle)
            .ok_or_else(|| coded_error("WasmpptHandleError", "unknown deck template handle"))
    }

    fn deck_template(&self, handle: u32) -> Result<&DeckTemplateRecord, JsValue> {
        self.deck_template_record(handle).map(Arc::as_ref)
    }

    fn deck_session(&self, handle: u32) -> Result<&DeckSessionRecord, JsValue> {
        self.deck_sessions
            .get(&handle)
            .ok_or_else(|| coded_error("WasmpptHandleError", "unknown deck session handle"))
    }

    fn deck_session_mut(&mut self, handle: u32) -> Result<&mut DeckSessionRecord, JsValue> {
        self.deck_sessions
            .get_mut(&handle)
            .ok_or_else(|| coded_error("WasmpptHandleError", "unknown deck session handle"))
    }
}

fn open_deck_revision_document(
    current: &PresentationDocument,
    previous: &PresentationOverlay,
    next: &PresentationOverlay,
    changed_parts: &[String],
    force_reopen: bool,
) -> Result<PresentationDocument, JsValue> {
    let source: Arc<dyn PackagePartSource> = Arc::new(next.clone());
    if force_reopen || !deck_overlay_graph_is_compatible(previous, next, changed_parts) {
        PresentationDocument::open_source(source).map_err(layout_error)
    } else {
        Ok(current.with_compatible_source(source))
    }
}

fn deck_overlay_graph_is_compatible(
    previous: &PresentationOverlay,
    next: &PresentationOverlay,
    changed_parts: &[String],
) -> bool {
    previous.part_names() == next.part_names()
        && !changed_parts.iter().any(|name| {
            name == "[Content_Types].xml"
                || name == "_rels/.rels"
                || name == "ppt/presentation.xml"
                || name.ends_with(".rels")
        })
}

impl SceneCache {
    fn new(maximum_bytes: usize) -> Self {
        Self {
            maximum_bytes,
            resident_bytes: 0,
            peak_bytes: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, key: (u32, [u8; 32])) -> Option<Vec<u8>> {
        let value = self.entries.get(&key).map(|bytes| bytes.to_vec());
        if value.is_some() {
            self.hits = self.hits.saturating_add(1);
            self.order.retain(|candidate| candidate != &key);
            self.order.push_back(key);
        } else {
            self.misses = self.misses.saturating_add(1);
        }
        value
    }

    fn insert(&mut self, key: (u32, [u8; 32]), bytes: Vec<u8>) {
        if bytes.len() > self.maximum_bytes {
            return;
        }
        if let Some(previous) = self.entries.remove(&key) {
            self.resident_bytes = self.resident_bytes.saturating_sub(previous.len());
        }
        self.order.retain(|candidate| candidate != &key);
        self.resident_bytes = self.resident_bytes.saturating_add(bytes.len());
        self.entries.insert(key, bytes.into());
        self.order.push_back(key);
        self.peak_bytes = self.peak_bytes.max(self.resident_bytes);
        while self.resident_bytes > self.maximum_bytes {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.resident_bytes = self.resident_bytes.saturating_sub(removed.len());
                self.evictions = self.evictions.saturating_add(1);
            }
        }
    }
}

fn require_revision(record: &LiveSessionRecord, revision: u32) -> Result<(), JsValue> {
    if record.session.revision() == revision {
        Ok(())
    } else {
        Err(coded_error(
            "WasmpptRevisionError",
            format!(
                "requested live revision {revision}, current revision is {}",
                record.session.revision()
            ),
        ))
    }
}

fn require_deck_revision(record: &DeckSessionRecord, revision: u32) -> Result<(), JsValue> {
    if record.revision == revision {
        Ok(())
    } else {
        Err(coded_error(
            "WasmpptRevisionError",
            format!(
                "requested deck revision {revision}, current revision is {}",
                record.revision
            ),
        ))
    }
}

fn cache_telemetry_array(cache: &SceneCache) -> Array {
    let output = Array::new();
    for value in [
        cache.resident_bytes as u64,
        cache.peak_bytes as u64,
        cache.entries.len() as u64,
        cache.hits,
        cache.misses,
        cache.evictions,
    ] {
        output.push(&JsValue::from_f64(value as f64));
    }
    output
}

fn deck_update_array(
    revision: u32,
    update: &IncrementalPlanUpdate,
    invalidated_slides: &[usize],
    changed_parts: &[String],
    full_fallback: bool,
    stats: wasmppt_opc::OverlayStats,
) -> Array {
    let output = Array::new();
    output.push(&JsValue::from(revision));
    output.push(&JsValue::from(update.plan.pages.len() as u32));
    let presentable = Array::new();
    for (index, page) in update.plan.pages.iter().enumerate() {
        if !page.hidden {
            presentable.push(&JsValue::from(index as u32));
        }
    }
    output.push(&presentable);
    let invalidated = Array::new();
    for index in invalidated_slides {
        invalidated.push(&JsValue::from(*index as u32));
    }
    output.push(&invalidated);
    let logical = Array::new();
    for id in &update.invalidated_logical_slides {
        logical.push(&JsValue::from(id.to_string()));
    }
    output.push(&logical);
    let removed = Array::new();
    for id in &update.invalidated_previous_pages {
        removed.push(&JsValue::from(id.to_string()));
    }
    output.push(&removed);
    let parts = Array::new();
    for part in changed_parts {
        parts.push(&JsValue::from(part.clone()));
    }
    output.push(&parts);
    output.push(&JsValue::from_f64(update.reused_pages as f64));
    output.push(&JsValue::from(full_fallback));
    for value in [
        stats.logical_parts,
        stats.materialized_parts,
        stats.materialized_bytes,
        stats.reused_source_bytes,
        stats.removed_parts,
    ] {
        output.push(&JsValue::from_f64(value as f64));
    }
    output
}

fn annotate_deck_semantics(
    display: &mut DisplayList,
    page: &wasmppt_deck::PhysicalPage,
    spec: &DeckSpec,
) -> Result<(), ()> {
    let mut nodes = std::collections::BTreeMap::new();
    for slide in &spec.logical_slides {
        index_semantic_nodes(&slide.nodes, &mut nodes);
    }
    let mut shape_id = 2u32;
    let mut reading_order = 0u32;
    if page.continuation.ordinal > 1 {
        if let Some(node_id) = page.continuation.repeated_heading_node_id {
            if let Some(node) = nodes.get(&node_id) {
                require_annotated_shape(
                    display,
                    shape_id,
                    None,
                    node.id,
                    &node.source,
                    reading_order,
                )?;
                shape_id = shape_id.saturating_add(1);
                reading_order = reading_order.saturating_add(1);
            }
        }
    }
    for shape in planned_shapes(page, spec) {
        let Some(fragment) = shape.fragments.first() else {
            continue;
        };
        if let Some(node) = nodes.get(&fragment.source_node_id) {
            require_annotated_shape(
                display,
                shape_id,
                Some(shape.frame),
                fragment.id,
                &node.source,
                reading_order,
            )?;
        }
        shape_id = shape_id.saturating_add(1);
        reading_order = reading_order.saturating_add(1);
    }
    Ok(())
}

fn require_annotated_shape(
    display: &mut DisplayList,
    shape_id: u32,
    expected_bounds: Option<wasmppt_deck::EmuRect>,
    semantic_id: StableId,
    source: &SourceRange,
    reading_order: u32,
) -> Result<(), ()> {
    if annotate_shape(
        display,
        shape_id,
        expected_bounds,
        semantic_id,
        source,
        reading_order,
    ) {
        Ok(())
    } else {
        Err(())
    }
}

fn annotate_shape(
    display: &mut DisplayList,
    shape_id: u32,
    expected_bounds: Option<wasmppt_deck::EmuRect>,
    semantic_id: StableId,
    source: &SourceRange,
    reading_order: u32,
) -> bool {
    let semantic = display.semantics.iter_mut().find(|semantic| {
        semantic.source.is_none()
            && semantic.shape_id == shape_id
            && expected_bounds.is_none_or(|bounds| {
                semantic.bounds.origin.x == bounds.x
                    && semantic.bounds.origin.y == bounds.y
                    && semantic.bounds.size.width == bounds.width
                    && semantic.bounds.size.height == bounds.height
            })
    });
    if let Some(semantic) = semantic {
        semantic.reading_order = reading_order;
        semantic.source = Some(SemanticSource {
            semantic_id: *semantic_id.as_bytes(),
            source: source.source.clone(),
            start: source.start,
            end: source.end,
        });
        true
    } else {
        false
    }
}

fn index_semantic_nodes<'a>(
    input: &'a [SemanticNode],
    output: &mut std::collections::BTreeMap<StableId, &'a SemanticNode>,
) {
    for node in input {
        output.insert(node.id, node);
        match &node.content {
            SemanticContent::Children(children) => index_semantic_nodes(children, output),
            SemanticContent::List(list) => {
                for item in &list.items {
                    index_semantic_nodes(&item.blocks, output);
                    for children in &item.children {
                        index_list_nodes(children, output);
                    }
                }
            }
            _ => {}
        }
    }
}

fn index_list_nodes<'a>(
    list: &'a wasmppt_deck::ListContent,
    output: &mut std::collections::BTreeMap<StableId, &'a SemanticNode>,
) {
    for item in &list.items {
        index_semantic_nodes(&item.blocks, output);
        for children in &item.children {
            index_list_nodes(children, output);
        }
    }
}

fn fingerprint_hex(fingerprint: [u8; 32]) -> String {
    fingerprint
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn live_update_array(
    update: &LiveSessionUpdate,
    full_fallback: bool,
    slide_count: usize,
    invalidated: &[usize],
) -> Array {
    let output = Array::new();
    output.push(&JsValue::from(update.revision));
    output.push(&JsValue::from(update.graph_changed));
    output.push(&JsValue::from(full_fallback));
    output.push(&JsValue::from(if full_fallback {
        "topology"
    } else if invalidated.is_empty() {
        "none"
    } else {
        "dependency"
    }));
    output.push(&JsValue::from(slide_count as u32));
    let invalidated_rows = Array::new();
    for index in invalidated {
        invalidated_rows.push(&JsValue::from(*index as u32));
    }
    output.push(&invalidated_rows);
    let changed_bindings = Array::new();
    for id in &update.changed_bindings {
        changed_bindings.push(&JsValue::from(id.clone()));
    }
    output.push(&changed_bindings);
    let changed_parts = Array::new();
    for name in &update.changed_parts {
        changed_parts.push(&JsValue::from(name.clone()));
    }
    output.push(&changed_parts);
    output.push(&JsValue::from_f64(update.reused_materialized_parts as f64));
    for value in [
        update.overlay_stats.logical_parts,
        update.overlay_stats.materialized_parts,
        update.overlay_stats.materialized_bytes,
        update.overlay_stats.reused_source_bytes,
        update.overlay_stats.removed_parts,
    ] {
        output.push(&JsValue::from_f64(value as f64));
    }
    output
}

fn deck_diagnostics_array(diagnostics: &[DeckDiagnostic]) -> Array {
    let output = Array::new();
    for diagnostic in diagnostics {
        let row = Array::new();
        row.push(&JsValue::from(diagnostic.code.0));
        row.push(
            &diagnostic
                .code
                .known_name()
                .map_or(JsValue::NULL, JsValue::from),
        );
        row.push(&JsValue::from(match diagnostic.severity {
            DiagnosticSeverity::Info => "info",
            DiagnosticSeverity::Warning => "warning",
            DiagnosticSeverity::Error => "error",
        }));
        row.push(&JsValue::from(diagnostic.message.as_str()));
        let source = diagnostic.source.as_ref().map(|source| {
            let value = Array::new();
            value.push(&JsValue::from(source.source.as_str()));
            value.push(&JsValue::from(source.start));
            value.push(&JsValue::from(source.end));
            value
        });
        row.push(
            &source
                .as_ref()
                .map_or(JsValue::NULL, |value| JsValue::from(value.clone())),
        );
        row.push(
            &diagnostic
                .node_id
                .map_or(JsValue::NULL, |id| JsValue::from(id.to_string())),
        );
        row.push(
            &diagnostic
                .page_id
                .map_or(JsValue::NULL, |id| JsValue::from(id.to_string())),
        );
        output.push(&row);
    }
    output
}

fn deck_layout_error(error: PlanError) -> JsValue {
    let code = error.code.known_name().unwrap_or("deck-planning-failed");
    let value = envelope_error(
        "WasmpptDeckLayoutError",
        "layout",
        code,
        error.to_string(),
        ErrorContext::default(),
    );
    let _ = Reflect::set(
        &value,
        &JsValue::from("diagnostics"),
        &deck_diagnostics_array(&error.diagnostics),
    );
    value
}

fn coded_error(name: &str, error: impl std::fmt::Display) -> JsValue {
    let (domain, code) = match name {
        "WasmpptPayloadError" => ("payload", "invalid-payload"),
        "WasmpptPlanError" => ("template", "invalid-plan"),
        "WasmpptDeckSpecError" => ("payload", "invalid-deck-spec"),
        "WasmpptDeckPlanError" => ("layout", "invalid-deck-plan"),
        "WasmpptDeckTemplateError" => ("template", "invalid-deck-template"),
        "WasmpptDeckLayoutError" => ("layout", "deck-planning-failed"),
        "WasmpptDeckComposeError" => ("generation", "deck-composition-failed"),
        "WasmpptOptionError" => ("runtime", "invalid-option"),
        "WasmpptHandleError" => ("runtime", "unknown-handle"),
        "WasmpptHandleSpaceError" => ("runtime", "handle-space-exhausted"),
        "WasmpptRevisionError" => ("runtime", "stale-revision"),
        "WasmpptLimitError" => ("runtime", "limit-exceeded"),
        _ => ("runtime", "internal"),
    };
    envelope_error(
        name,
        domain,
        code,
        error.to_string(),
        ErrorContext::default(),
    )
}

fn opc_error(error: OpcError) -> JsValue {
    envelope_error(
        "WasmpptPackageError",
        "package",
        opc_error_code(error.code()),
        error.to_string(),
        ErrorContext::default(),
    )
}

fn compile_error(error: CompileError) -> JsValue {
    envelope_error(
        compile_error_name(error.code()),
        "template",
        compile_error_code(error.code()),
        error.to_string(),
        ErrorContext {
            cause_code: error.cause_code(),
            ..ErrorContext::default()
        },
    )
}

fn generate_error(error: GenerateError) -> JsValue {
    let domain = if error.code() == GenerateErrorCode::InvalidRevision {
        "runtime"
    } else {
        "generation"
    };
    envelope_error(
        generate_error_name(error.code()),
        domain,
        generate_error_code(error.code()),
        error.to_string(),
        ErrorContext {
            cause_code: error.cause_code(),
            ..ErrorContext::default()
        },
    )
}

fn layout_error(error: LayoutError) -> JsValue {
    envelope_error(
        "WasmpptLayoutError",
        "layout",
        layout_error_code(error.code()),
        error.to_string(),
        ErrorContext {
            cause_code: error.cause_code(),
            part_name: error.part_name(),
            offset: error.offset(),
            slide_index: error.slide_index(),
        },
    )
}

#[derive(Default)]
struct ErrorContext<'a> {
    cause_code: Option<&'a str>,
    part_name: Option<&'a str>,
    offset: Option<usize>,
    slide_index: Option<usize>,
}

fn envelope_error(
    name: &str,
    domain: &str,
    code: &str,
    message: String,
    context: ErrorContext<'_>,
) -> JsValue {
    let js_error = JavaScriptError::new(&message);
    js_error.set_name(name);
    let envelope = Object::new();
    set_property(&envelope, "version", &JsValue::from(1));
    set_property(&envelope, "domain", &JsValue::from(domain));
    set_property(&envelope, "code", &JsValue::from(code));
    set_property(&envelope, "message", &JsValue::from(message));
    if let Some(value) = context.cause_code {
        set_property(&envelope, "causeCode", &JsValue::from(value));
    }
    if let Some(value) = context.part_name {
        set_property(&envelope, "partName", &JsValue::from(value));
    }
    if let Some(value) = context.offset {
        set_property(&envelope, "offset", &JsValue::from_f64(value as f64));
    }
    if let Some(value) = context.slide_index {
        set_property(&envelope, "slideIndex", &JsValue::from_f64(value as f64));
    }
    set_property(js_error.as_ref(), "wasmppt", envelope.as_ref());
    js_error.into()
}

fn set_property(target: &JsValue, name: &str, value: &JsValue) {
    let _ = Reflect::set(target, &JsValue::from(name), value);
}

fn js_value_as_js_error(error: JsValue) -> JsError {
    let message = error
        .dyn_ref::<JavaScriptError>()
        .and_then(|error| error.message().as_string())
        .unwrap_or_else(|| "wasmppt preparation failed".to_owned());
    JsError::new(&message)
}

fn decode_macro_policy(value: u8) -> Result<MacroPolicy, JsValue> {
    match value {
        0 => Ok(MacroPolicy::Strip),
        1 => Ok(MacroPolicy::Reject),
        _ => Err(coded_error(
            "WasmpptOptionError",
            "invalid macro policy tag",
        )),
    }
}

const fn compile_error_name(value: CompileErrorCode) -> &'static str {
    match value {
        CompileErrorCode::InvalidTemplate => "WasmpptCompileError",
        CompileErrorCode::MacroPresent => "WasmpptMacroPresentError",
        _ => "WasmpptCompileError",
    }
}

const fn compile_error_code(value: CompileErrorCode) -> &'static str {
    match value {
        CompileErrorCode::InvalidTemplate => "invalid-template",
        CompileErrorCode::MacroPresent => "macro-present",
        _ => "unknown",
    }
}

const fn layout_error_code(value: LayoutErrorCode) -> &'static str {
    match value {
        LayoutErrorCode::Package => "invalid-package",
        LayoutErrorCode::InvalidPresentation => "invalid-presentation",
        LayoutErrorCode::MissingPresentation => "missing-presentation",
        LayoutErrorCode::InvalidSlide => "invalid-slide",
        LayoutErrorCode::LimitExceeded => "limit-exceeded",
        _ => "unknown",
    }
}

const fn opc_error_code(value: OpcErrorCode) -> &'static str {
    match value {
        OpcErrorCode::Io => "io",
        OpcErrorCode::Truncated => "truncated",
        OpcErrorCode::InvalidSignature => "invalid-signature",
        OpcErrorCode::InvalidField => "invalid-field",
        OpcErrorCode::InvalidPath => "invalid-path",
        OpcErrorCode::DuplicateEntry => "duplicate-entry",
        OpcErrorCode::UnsupportedCompression => "unsupported-compression",
        OpcErrorCode::UnsupportedEncryption => "unsupported-encryption",
        OpcErrorCode::UnsupportedMultiDisk => "unsupported-multi-disk",
        OpcErrorCode::UnsupportedZip64 => "unsupported-zip64",
        OpcErrorCode::LimitExceeded => "limit-exceeded",
        OpcErrorCode::OverlappingEntries => "overlapping-entries",
        OpcErrorCode::ChecksumMismatch => "checksum-mismatch",
        OpcErrorCode::SizeMismatch => "size-mismatch",
        _ => "unknown",
    }
}

const fn binding_kind_name(value: BindingKind) -> &'static str {
    match value {
        BindingKind::Text => "text",
        BindingKind::Image => "image",
        BindingKind::Chart => "chart",
    }
}

const fn binding_source_name(value: BindingSource) -> &'static str {
    match value {
        BindingSource::VisibleToken => "visible-token",
        BindingSource::ShapeMetadata => "shape-metadata",
        BindingSource::Manifest => "manifest",
    }
}

const fn binding_diagnostic_name(value: BindingDiagnosticCode) -> &'static str {
    match value {
        BindingDiagnosticCode::MissingTarget => "missing-target",
        BindingDiagnosticCode::DuplicateId => "duplicate-id",
        BindingDiagnosticCode::AmbiguousTarget => "ambiguous-target",
        BindingDiagnosticCode::UnsupportedKind => "unsupported-kind",
        BindingDiagnosticCode::InvalidManifest => "invalid-manifest",
        BindingDiagnosticCode::InvalidSlide => "invalid-slide",
        _ => "unknown",
    }
}

const fn generate_error_name(value: GenerateErrorCode) -> &'static str {
    match value {
        GenerateErrorCode::InvalidTemplate => "WasmpptInvalidTemplateError",
        GenerateErrorCode::IncompletePlan => "WasmpptIncompletePlanError",
        GenerateErrorCode::PlanMismatch => "WasmpptPlanMismatchError",
        GenerateErrorCode::MissingValue => "WasmpptMissingValueError",
        GenerateErrorCode::InvalidBindingRange => "WasmpptBindingRangeError",
        GenerateErrorCode::Package => "WasmpptPackageError",
        GenerateErrorCode::Xml => "WasmpptXmlError",
        GenerateErrorCode::InvalidImage => "WasmpptImageError",
        GenerateErrorCode::InvalidChart => "WasmpptChartError",
        GenerateErrorCode::InvalidTable => "WasmpptTableError",
        GenerateErrorCode::InvalidRevision => "WasmpptRevisionError",
        GenerateErrorCode::MacroPresent => "WasmpptMacroPresentError",
        _ => "WasmpptGenerateError",
    }
}

const fn generate_error_code(value: GenerateErrorCode) -> &'static str {
    match value {
        GenerateErrorCode::InvalidTemplate => "invalid-template",
        GenerateErrorCode::IncompletePlan => "incomplete-plan",
        GenerateErrorCode::PlanMismatch => "plan-mismatch",
        GenerateErrorCode::MissingValue => "missing-value",
        GenerateErrorCode::InvalidBindingRange => "invalid-binding-range",
        GenerateErrorCode::Package => "package",
        GenerateErrorCode::Xml => "xml",
        GenerateErrorCode::InvalidImage => "invalid-image",
        GenerateErrorCode::InvalidChart => "invalid-chart",
        GenerateErrorCode::InvalidTable => "invalid-table",
        GenerateErrorCode::InvalidRevision => "stale-revision",
        GenerateErrorCode::MacroPresent => "macro-present",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use wasmppt_deck::{
        DeckResource, EmuRect, LogicalSlide, LogicalSlideKind, PixelSize, PlaceholderIdentity,
        RegionRole, ResourceKind, RichText, RichTextRun, SemanticRole, SplitPolicy, SvgContent,
        TemplateLayout, TemplateLayoutCapability, TemplateRegion, TextMargins, TextMarks,
    };

    use super::*;

    const POTX: &[u8] = include_bytes!("../../../fixtures/dogfood/garden.potx");

    #[test]
    fn deck_preview_and_export_share_one_overlay_and_wpdl_carries_source_identity() {
        let mut engine = WasmpptEngine::new();
        let (compiled, template) = test_deck_template(&mut engine);
        let spec = deck_spec();
        let encoded = spec.encode(&DeckLimits::default()).unwrap();
        let session = engine.create_deck_session(template, &encoded).unwrap();
        let record = engine.deck_session(session).unwrap();
        assert!(record.plan.pages.iter().any(|page| page.hidden));
        assert!(record.plan.pages.iter().any(|page| !page.hidden));
        let fragment_id = record.plan.pages[0].regions[0].fragments[0].id;

        let display = engine.resolve_deck_session_slide(session, 0, 0).unwrap();
        assert!(
            display
                .windows(b"deck.md".len())
                .any(|bytes| bytes == b"deck.md")
        );
        assert!(
            display
                .windows(16)
                .any(|bytes| bytes == fragment_id.as_bytes())
        );

        let geometry_drift_is_hard_failure = {
            let record = engine.deck_session(session).unwrap();
            let resolved = record.document.resolve_slide(0).unwrap();
            let mut drifted = DisplayList::from_resolve(&resolved);
            drifted
                .semantics
                .iter_mut()
                .find(|semantic| semantic.shape_id == 2)
                .unwrap()
                .bounds
                .origin
                .x += 1;
            annotate_deck_semantics(&mut drifted, &record.plan.pages[0], &record.spec).is_err()
        };
        assert!(geometry_drift_is_hard_failure);

        let expected = {
            let record = engine.deck_session(session).unwrap();
            let resolved = record.document.resolve_slide(0).unwrap();
            DisplayList::from_resolve(&resolved).structural_signature()
        };
        let generation = engine.start_deck_session_generation(session, 0).unwrap();
        let mut pptx = Vec::new();
        while !engine.generation_done(generation).unwrap() {
            pptx.extend(engine.generation_pull(generation, 4096).unwrap());
        }
        let exported = PresentationDocument::open(pptx)
            .unwrap()
            .resolve_slide(0)
            .unwrap();
        assert_eq!(
            DisplayList::from_resolve(&exported).structural_signature(),
            expected
        );

        assert!(engine.release_generation(generation));
        assert!(engine.release_deck_session(session));
        assert!(engine.release_deck_template(template));
        assert!(engine.release_deck_template(compiled));
    }

    #[test]
    fn deck_preview_semantics_follow_coalesced_inline_text_shapes() {
        let spec = inline_formula_deck_spec();
        let choice = wasmppt_deck::TypeChoice { font_size: 2_000 };
        let fragment =
            |fragment_id: u8, node_id: u8, x: i64, width: i64| wasmppt_deck::PlannedFragment {
                table_row_heights: Vec::new(),
                id: id(fragment_id),
                source_node_id: id(node_id),
                slice: wasmppt_deck::FragmentSlice::Whole,
                frame: EmuRect {
                    x,
                    y: 200,
                    width,
                    height: 400,
                },
                type_choice: choice,
                media: None,
                repeat_table_header_rows: 0,
            };
        let page = wasmppt_deck::PhysicalPage {
            id: id(30),
            logical_slide_id: id(2),
            template_layout_id: id(100),
            topology: wasmppt_deck::TopologyChoice::stack(),
            hidden: false,
            continuation: wasmppt_deck::Continuation {
                ordinal: 1,
                total: 1,
                repeated_heading_node_id: None,
                label: None,
            },
            regions: vec![
                wasmppt_deck::PlannedRegion {
                    template_region_id: id(101),
                    placement: wasmppt_deck::RegionPlacement::Slot(0),
                    frame: EmuRect {
                        x: 100,
                        y: 200,
                        width: 300,
                        height: 400,
                    },
                    fragments: vec![fragment(40, 4, 100, 300)],
                },
                wasmppt_deck::PlannedRegion {
                    template_region_id: id(101),
                    placement: wasmppt_deck::RegionPlacement::Slot(0),
                    frame: EmuRect {
                        x: 400,
                        y: 200,
                        width: 350,
                        height: 400,
                    },
                    fragments: vec![fragment(41, 5, 400, 350)],
                },
            ],
        };
        let shapes = planned_shapes(&page, &spec);
        assert_eq!(shapes.len(), 1);
        let mut display = DisplayList {
            size: wasmppt_layout::EmuSize {
                width: 1_000,
                height: 1_000,
            },
            commands: Vec::new(),
            group_transforms: Vec::new(),
            strings: Vec::new(),
            images: Vec::new(),
            embedded_fonts: Vec::new(),
            semantics: vec![wasmppt_display::SemanticElement {
                first_command: 0,
                command_count: 0,
                shape_id: 2,
                z_order: 0,
                reading_order: 0,
                kind: wasmppt_display::SemanticKind::Shape,
                bounds: wasmppt_layout::EmuRect {
                    origin: wasmppt_layout::EmuPoint {
                        x: shapes[0].frame.x,
                        y: shapes[0].frame.y,
                    },
                    size: wasmppt_layout::EmuSize {
                        width: shapes[0].frame.width,
                        height: shapes[0].frame.height,
                    },
                },
                name: "Content".to_owned(),
                alternative_text: None,
                hyperlink: None,
                source: None,
            }],
            diagnostics: Vec::new(),
        };

        annotate_deck_semantics(&mut display, &page, &spec).unwrap();
        assert_eq!(
            display.semantics[0].source.as_ref().unwrap().semantic_id,
            *id(40).as_bytes()
        );
    }

    #[test]
    fn replacing_generated_media_reopens_the_package_relationship_graph() {
        let mut engine = WasmpptEngine::new();
        let (_compiled, template) = test_deck_template(&mut engine);
        let initial_spec = svg_deck_spec(20, "#2563eb");
        let template = engine.deck_template_record(template).unwrap();
        let initial_plan = DeckPlanner::default()
            .plan(
                &initial_spec,
                &template.plan,
                &FontCatalog::default(),
                &DeckLimits::default(),
            )
            .unwrap();
        let initial_overlay = DeckComposer
            .compose(
                template.bytes.clone(),
                &initial_spec,
                &template.plan,
                &initial_plan,
                &DeckLimits::default(),
                &ComposeLimits::default(),
            )
            .unwrap();
        let initial_document =
            PresentationDocument::open_source(Arc::new(initial_overlay.clone())).unwrap();
        let next_spec = svg_deck_spec(21, "#db2777");
        let update = DeckPlanner::default()
            .replan(
                &initial_spec,
                &initial_plan,
                &next_spec,
                &template.plan,
                &FontCatalog::default(),
                &DeckLimits::default(),
            )
            .unwrap();
        assert_eq!(initial_plan.pages.len(), update.plan.pages.len());
        let next_overlay = DeckComposer
            .compose(
                template.bytes.clone(),
                &next_spec,
                &template.plan,
                &update.plan,
                &DeckLimits::default(),
                &ComposeLimits::default(),
            )
            .unwrap();
        let changed_parts = next_overlay.changed_parts_since(&initial_overlay);
        assert!(changed_parts.iter().any(|name| name.ends_with(".rels")));
        let document = open_deck_revision_document(
            &initial_document,
            &initial_overlay,
            &next_overlay,
            &changed_parts,
            false,
        )
        .unwrap();
        let resolved = document.resolve_slide(0).unwrap();
        let part_name = resolved
            .slide
            .elements
            .iter()
            .find_map(|element| match &element.kind {
                wasmppt_layout::ElementKind::Image {
                    part_name: Some(part_name),
                    ..
                } => Some(part_name.as_str()),
                _ => None,
            })
            .unwrap();
        assert_eq!(part_name, format!("ppt/media/deck-{}.svg", id(21)));
        assert!(!document.read_part(part_name).unwrap().is_empty());
    }

    fn test_deck_template(engine: &mut WasmpptEngine) -> (u32, u32) {
        let compiled = engine.prepare_deck_template(POTX).unwrap();
        let mut template_plan = engine
            .deck_template(compiled)
            .unwrap()
            .plan
            .as_ref()
            .clone();
        template_plan.diagnostics.clear();
        template_plan.layouts = vec![TemplateLayout {
            id: id(100),
            capability: TemplateLayoutCapability::ContentEnvelope,
            matching_name: "test-content".to_owned(),
            source_part: "ppt/slideLayouts/slideLayout1.xml".to_owned(),
            master_part: "ppt/slideMasters/slideMaster1.xml".to_owned(),
            region_ids: vec![id(101)],
            asset_ids: vec![],
            background: None,
        }];
        template_plan.regions = vec![TemplateRegion {
            id: id(101),
            layout_id: id(100),
            role: RegionRole::Body,
            placeholder: PlaceholderIdentity {
                kind: "body".to_owned(),
                index: 0,
            },
            frame: EmuRect {
                x: 500_000,
                y: 500_000,
                width: template_plan.page_size.width - 1_000_000,
                height: template_plan.page_size.height - 1_000_000,
            },
            bleed_frame: None,
            generation_frame: None,
            minimum_font_size: 0,
            generation_style: Default::default(),
            list_text_levels: Vec::new(),
            margins: TextMargins::default(),
            text_levels: vec![],
            accepts: vec![SemanticRole::Prose, SemanticRole::Diagram],
            required: true,
        }];
        let template = engine
            .insert_deck_template(POTX.to_vec().into(), template_plan, true)
            .unwrap();
        (compiled, template)
    }

    fn svg_deck_spec(resource: u8, fill: &str) -> DeckSpec {
        let fallback_resource = resource + 100;
        DeckSpec {
            layout: wasmppt_deck::DeckLayoutOptions::default(),
            id: id(1),
            logical_slides: vec![LogicalSlide {
                id: id(2),
                source: SourceRange::new("deck.md", 0, 24),
                kind: LogicalSlideKind::Content,
                hidden: false,
                nodes: vec![SemanticNode {
                    id: id(3),
                    source: SourceRange::new("deck.md", 4, 24),
                    role: SemanticRole::Diagram,
                    split: SplitPolicy::Never,
                    content: SemanticContent::Svg(SvgContent {
                        resource_id: id(resource),
                        fallback_resource_id: Some(id(fallback_resource)),
                        source_text: Some("x = y".to_owned()),
                    }),
                }],
                media_text_relations: Vec::new(),
            }],
            resources: vec![
                DeckResource {
                    id: id(resource),
                    kind: ResourceKind::Svg,
                    media_type: "image/svg+xml".to_owned(),
                    bytes: format!(
                        r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="20" viewBox="0 0 100 20"><rect width="100" height="20" fill="{fill}"/></svg>"#,
                    )
                    .into_bytes().into(),
                    intrinsic_size: Some(PixelSize {
                        width: 100,
                        height: 20,
                    }),
                },
                DeckResource {
                    id: id(fallback_resource),
                    kind: ResourceKind::RasterImage,
                    media_type: "image/png".to_owned(),
                    bytes: test_png().into(),
                    intrinsic_size: Some(PixelSize {
                        width: 1,
                        height: 1,
                    }),
                },
            ],
        }
    }

    fn inline_formula_deck_spec() -> DeckSpec {
        let role = SemanticRole::Prose;
        let text = |node: u8, start: u32, value: &str| SemanticNode {
            id: id(node),
            source: SourceRange::new("deck.md", start, start + value.len() as u32),
            role,
            split: SplitPolicy::Never,
            content: SemanticContent::Text(RichText {
                runs: vec![RichTextRun {
                    math: None,
                    text: value.to_owned(),
                    marks: TextMarks::default(),
                    hyperlink: None,
                }],
            }),
        };
        DeckSpec {
            layout: wasmppt_deck::DeckLayoutOptions::default(),
            id: id(1),
            logical_slides: vec![LogicalSlide {
                id: id(2),
                source: SourceRange::new("deck.md", 0, 40),
                kind: LogicalSlideKind::Content,
                hidden: false,
                nodes: vec![SemanticNode {
                    id: id(3),
                    source: SourceRange::new("deck.md", 0, 40),
                    role,
                    split: SplitPolicy::Children,
                    content: SemanticContent::Children(vec![
                        text(4, 0, "The "),
                        text(5, 4, "unit "),
                        SemanticNode {
                            id: id(6),
                            source: SourceRange::new("deck.md", 9, 12),
                            role,
                            split: SplitPolicy::Never,
                            content: SemanticContent::Svg(SvgContent {
                                resource_id: id(20),
                                fallback_resource_id: Some(id(21)),
                                source_text: Some("$V$".to_owned()),
                            }),
                        },
                        text(7, 12, " turns."),
                    ]),
                }],
                media_text_relations: Vec::new(),
            }],
            resources: vec![
                DeckResource {
                    id: id(20),
                    kind: ResourceKind::Svg,
                    media_type: "image/svg+xml".to_owned(),
                    bytes: br#"<svg xmlns="http://www.w3.org/2000/svg" width="1.742ex" height="1.595ex" viewBox="0 -683 770 705"><path d="M0 0L385 683L770 0Z"/></svg>"#.to_vec().into(),
                    intrinsic_size: Some(PixelSize {
                        width: 35,
                        height: 32,
                    }),
                },
                DeckResource {
                    id: id(21),
                    kind: ResourceKind::RasterImage,
                    media_type: "image/png".to_owned(),
                    bytes: test_png().into(),
                    intrinsic_size: Some(PixelSize {
                        width: 1,
                        height: 1,
                    }),
                },
            ],
        }
    }

    fn test_png() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x08,
            0x1d, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x80, 0x02, 0x3f, 0x0a, 0x1e,
            0x96, 0xa9, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ]
    }

    fn deck_spec() -> DeckSpec {
        DeckSpec {
            layout: wasmppt_deck::DeckLayoutOptions::default(),
            id: id(1),
            logical_slides: vec![
                logical_slide(2, 3, false, "Visible"),
                logical_slide(4, 5, true, "Hidden"),
            ],
            resources: vec![],
        }
    }

    fn logical_slide(slide: u8, node: u8, hidden: bool, text: &str) -> LogicalSlide {
        LogicalSlide {
            id: id(slide),
            source: SourceRange::new(
                "deck.md",
                u32::from(node) * 10 - 1,
                u32::from(node) * 10 + 10,
            ),
            kind: LogicalSlideKind::Content,
            hidden,
            nodes: vec![SemanticNode {
                id: id(node),
                source: SourceRange::new("deck.md", u32::from(node) * 10, u32::from(node) * 10 + 9),
                role: SemanticRole::Prose,
                split: SplitPolicy::Text,
                content: SemanticContent::Text(RichText {
                    runs: vec![RichTextRun {
                        math: None,
                        text: text.to_owned(),
                        marks: TextMarks::default(),
                        hyperlink: None,
                    }],
                }),
            }],
            media_text_relations: Vec::new(),
        }
    }

    fn id(value: u8) -> StableId {
        StableId::from_bytes([value; 16])
    }
}
