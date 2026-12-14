use std::collections::BTreeMap;

use wasmppt_deck::{
    Emu, EmuRect, EmuSize, FragmentSlice, PixelSize, RegionRole, SemanticContent, SemanticNode,
    SemanticRole, StableId, TemplateRegion, inspect_media_size,
};
use wasmppt_shaper::{ShapeOptions, line_breaks, shape};

use crate::{FontCatalog, PlannerLimits, flow::code_line};

const EMU_PER_POINT: i64 = 12_700;
const CSS_PIXEL_EMU: i64 = 9_525;
const MATH_SVG_BASE_FONT_SIZE: u32 = 1_200;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MeasureError {
    WorkLimit,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Measured {
    pub(crate) height: Emu,
    pub(crate) width: WidthDemand,
    pub(crate) font_size: u32,
    pub(crate) font_risk: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct WidthDemand {
    pub(crate) min: Emu,
    pub(crate) preferred: Emu,
    pub(crate) max: Emu,
}

pub(crate) struct Measurer<'a> {
    pub(crate) inline_measurer: Option<&'a crate::InlineTextMeasurer<'a>>,
    pub(crate) inline_theme: Option<&'a wasmppt_deck::TemplateTheme>,
    pub(crate) inline_digest: std::cell::RefCell<sha2::Sha256>,
    inline_advances: std::cell::RefCell<crate::advances::InlineAdvanceCache>,
    fonts: &'a FontCatalog,
    limits: &'a PlannerLimits,
    resources: BTreeMap<StableId, PixelSize>,
    cache: BTreeMap<MeasureKey, CachedMeasurement>,
    measurements: usize,
    candidate_assignments: usize,
    caption_font_size: u32,
    table_font_size: u32,
    cached_advances: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct CachedMeasurement {
    dimensions: Option<Measured>,
    advance: Option<Emu>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct MeasureKey {
    node: [u8; 16],
    slice: SliceKey,
    role: RegionRole,
    region: [u8; 16],
    width: Emu,
    height: Emu,
    font_size: u32,
    repeat_table_header_rows: u32,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum SliceKey {
    Whole,
    Text(u32, u32),
    List(u32, u32),
    Table(u32, u32),
    Code(u32, u32),
}

impl<'a> Measurer<'a> {
    pub(crate) fn new(
        fonts: &'a FontCatalog,
        spec: &wasmppt_deck::DeckSpec,
        limits: &'a PlannerLimits,
    ) -> Self {
        Self {
            inline_measurer: None,
            inline_theme: None,
            inline_digest: std::cell::RefCell::new(sha2::Sha256::default()),
            inline_advances: std::cell::RefCell::default(),
            fonts,
            limits,
            resources: spec
                .resources
                .iter()
                .filter_map(|resource| inspect_media_size(resource).map(|size| (resource.id, size)))
                .collect(),
            cache: BTreeMap::new(),
            measurements: 0,
            candidate_assignments: 0,
            caption_font_size: spec.layout.presentation.typography().3,
            table_font_size: spec.layout.presentation.typography().1,
            cached_advances: 0,
        }
    }

    pub(crate) fn record_candidate(&mut self) {
        self.candidate_assignments = self.candidate_assignments.saturating_add(1);
    }
    pub(crate) fn candidate_count(&self) -> usize {
        self.candidate_assignments
    }

    pub(crate) fn measurement_count(&self) -> usize {
        self.measurements
    }

    /// Only authored caption roles in generation-opted regions use caption typography.
    /// Ordinary text and lists share body type; table type is capped at its role target.
    pub(crate) fn font_size_for_role(
        &self,
        node: &SemanticNode,
        region: &TemplateRegion,
        body_size: u32,
    ) -> u32 {
        if node.role == SemanticRole::Caption && region.generation_frame.is_some() {
            region
                .generation_style
                .caption_font_size
                .unwrap_or(self.caption_font_size)
        } else if node.role == SemanticRole::Table && region.generation_frame.is_some() {
            body_size.min(
                region
                    .generation_style
                    .table_font_size
                    .unwrap_or(self.table_font_size),
            )
        } else {
            body_size
        }
    }

    pub(crate) fn floor_for_role(
        &self,
        node: &SemanticNode,
        region: &TemplateRegion,
        policy_floor: u32,
    ) -> u32 {
        if node.role == SemanticRole::Caption && region.generation_frame.is_some() {
            region
                .generation_style
                .caption_font_size
                .unwrap_or(self.caption_font_size)
        } else if node.role == SemanticRole::Table && region.generation_frame.is_some() {
            region.minimum_font_size.max(policy_floor).min(
                region
                    .generation_style
                    .table_font_size
                    .unwrap_or(self.table_font_size),
            )
        } else {
            region.minimum_font_size.max(policy_floor)
        }
    }

    pub(crate) fn measure(
        &mut self,
        node: &SemanticNode,
        slice: FragmentSlice,
        region: &TemplateRegion,
        frame: EmuRect,
        font_size: u32,
        repeat_table_header_rows: u32,
    ) -> Result<Measured, MeasureError> {
        let key = MeasureKey {
            node: *node.id.as_bytes(),
            slice: slice.into(),
            role: region.role,
            region: *region.id.as_bytes(),
            width: frame.width,
            // Text/table demand is independent of the remaining allocation height.
            // Media retains height because contain fitting depends on both dimensions.
            height: if matches!(
                node.content,
                SemanticContent::Text(_)
                    | SemanticContent::Code(_)
                    | SemanticContent::List(_)
                    | SemanticContent::Table(_)
            ) {
                0
            } else {
                frame.height
            },
            font_size,
            repeat_table_header_rows,
        };
        if let Some(measured) = self.cache.get(&key).and_then(|value| value.dimensions) {
            return Ok(measured);
        }
        if self.measurements == self.limits.max_measurements {
            return Err(MeasureError::WorkLimit);
        }
        self.measurements += 1;

        let usable_width = frame
            .width
            .saturating_sub(region.margins.left)
            .saturating_sub(region.margins.right)
            .max(1);
        let default_size = region
            .text_levels
            .first()
            .and_then(|level| level.font_size)
            .unwrap_or(default_font_size(node.role));
        let font_size = if font_size == 0 {
            default_size
        } else {
            font_size
        };
        let (text, blocks, rows, aspect) = self.measure_content(node, slice);
        let requested_family = region
            .text_levels
            .first()
            .and_then(|level| level.latin_typeface.as_deref());
        let requested_font = requested_family.and_then(|family| self.fonts.font(family));
        let exact = requested_font.or_else(|| {
            self.fonts
                .default_family
                .as_deref()
                .and_then(|family| self.fonts.font(family))
        });
        let table_has_text = match &node.content {
            SemanticContent::Table(table) => table.rows.iter().any(|row| {
                row.cells
                    .iter()
                    .any(|cell| !cell.content.layout_text().is_empty())
            }),
            _ => false,
        };
        let missing_requested_font = requested_family.is_some() && requested_font.is_none();
        let font_risk = ((missing_requested_font || exact.is_none())
            && (!text.is_empty() || table_has_text))
            || (self.fonts.font(wasmppt_deck::CODE_TYPEFACE).is_none() && uses_code(node));
        let line_height =
            (font_size_to_emu(font_size).saturating_mul(6) / 5).saturating_mul(i64::from(
                region
                    .text_levels
                    .first()
                    .and_then(|style| style.line_spacing_percent)
                    .unwrap_or(100_000),
            )) / 100_000;
        let paragraph_width = |level| {
            let (margin, indent) =
                wasmppt_deck::paragraph_indentation(region.text_levels.first(), level, false);
            usable_width
                .saturating_sub(margin.max(margin.saturating_add(indent)).max(0))
                .max(1)
        };
        let code_font = self.fonts.font(wasmppt_deck::CODE_TYPEFACE);
        let paragraph_lines = |block: &SemanticNode,
                               slice: FragmentSlice,
                               level: u8,
                               prefix: Option<&str>| {
            let (margin, indent) = if matches!(node.content, SemanticContent::List(_)) {
                wasmppt_deck::list_paragraph_indentation(region, level, prefix.is_some())
            } else {
                wasmppt_deck::paragraph_indentation(region.text_levels.first(), level, false)
            };
            let width = if matches!(node.content, SemanticContent::List(_)) || prefix.is_some() {
                usable_width
                    .saturating_sub(margin.saturating_add(indent))
                    .max(1)
            } else {
                paragraph_width(level)
            };
            match &block.content {
                SemanticContent::Text(text) => {
                    if (missing_requested_font || exact.is_none()) && self.inline_measurer.is_some()
                    {
                        wrapped_rich_lines(
                            text,
                            slice,
                            width,
                            prefix.map(|text| (text, indent.saturating_neg().max(0))),
                            &|rich, range| self.inline_rich_advance(rich, range, region, font_size),
                        )
                    } else {
                        rich_lines(
                            text,
                            slice,
                            width,
                            exact,
                            code_font,
                            font_size,
                            prefix.map(|text| (text, indent.saturating_neg().max(0))),
                        )
                    }
                }
                SemanticContent::Code(code) => {
                    let (start, end) = match slice {
                        FragmentSlice::CodeLines { start, end } => (start as usize, end as usize),
                        _ => (0, usize::MAX),
                    };
                    wasmppt_deck::logical_code_lines(&code.code)
                        .skip(start)
                        .take(end - start)
                        .enumerate()
                        .map(|(index, line)| {
                            let label = if index == 0 { prefix.unwrap_or("") } else { "" };
                            let content = format!("{label}{line}");
                            let extra = if label.is_empty() {
                                0
                            } else {
                                indent
                                    .saturating_neg()
                                    .max(0)
                                    .saturating_sub(code_advance(label, code_font, font_size))
                                    .max(0)
                            };
                            wrapped_lines(&content, width, &|range| {
                                Some(
                                    code_advance(&content[range.clone()], code_font, font_size)
                                        .saturating_add(if range.start == 0 { extra } else { 0 }),
                                )
                            })
                            .unwrap_or(1)
                        })
                        .fold(0, u32::saturating_add)
                }
                _ => 0,
            }
        };
        let lines = if let SemanticContent::List(list) = &node.content {
            let (start, end) = match slice {
                FragmentSlice::ListItems { start, end } => (start as usize, end as usize),
                _ => (0, list.items.len()),
            };
            list_lines(
                list.items.get(start..end).unwrap_or(&[]),
                0,
                list.ordered,
                list.start.saturating_add(start as u32),
                &paragraph_lines,
            )
        } else {
            paragraph_lines(node, slice, 0, None)
        };
        let spacing = if let SemanticContent::List(list) = &node.content {
            let (start, end) = match slice {
                FragmentSlice::ListItems { start, end } => (start as usize, end as usize),
                _ => (0, list.items.len()),
            };
            let items = list.items.get(start..end).unwrap_or(&[]);
            list_item_spacing(items, region, 0)
                .saturating_sub(last_list_item_spacing(items, region, 0))
        } else {
            0
        };
        let text_height = line_height
            .saturating_mul(i64::from(lines))
            .saturating_add(spacing);
        let block_height = line_height.saturating_mul(i64::from(blocks));
        let width = if let SemanticContent::Table(table) = &node.content {
            if self.inline_measurer.is_some() {
                let cell_region = table_text_region(region);
                table_width_demand_by(table, line_height, &|text, header| {
                    let (font_size, line_height) =
                        table_type_metrics(font_size, line_height, header);
                    width_demand(&text.layout_text(), line_height, &|range| {
                        self.inline_rich_advance(text, range, &cell_region, font_size)
                    })
                })
            } else {
                measure_width_demand(
                    node,
                    slice,
                    (exact, code_font),
                    font_size,
                    line_height,
                    aspect,
                )
            }
        } else {
            measure_width_demand(
                node,
                slice,
                (exact, code_font),
                font_size,
                line_height,
                aspect,
            )
        };
        let table_height = match &node.content {
            SemanticContent::Table(table) => {
                let column_widths =
                    table_column_widths(table, slice, exact, usable_width, font_size, line_height);
                measure_table_rows(table, slice, repeat_table_header_rows, &|row, header| {
                    let (font_size, line_height) =
                        table_type_metrics(font_size, line_height, header);
                    self.table_row_height(
                        row,
                        exact,
                        &column_widths,
                        region,
                        font_size,
                        line_height,
                    )
                })
            }
            _ => line_height
                .saturating_mul(2)
                .saturating_mul(i64::from(rows)),
        };
        let media_height = aspect
            .map(|(width, height)| {
                if node.role == SemanticRole::DisplayMath {
                    return display_math_natural_size(PixelSize { width, height }, font_size)
                        .height
                        .min(frame.height);
                }
                let aspect_height = usable_width
                    .saturating_mul(i64::from(height))
                    .checked_div(i64::from(width).max(1))
                    .unwrap_or(frame.height);
                let usable_height = frame
                    .height
                    .saturating_sub(region.margins.top)
                    .saturating_sub(region.margins.bottom)
                    .max(1);
                let contained_width = usable_height
                    .saturating_mul(i64::from(width))
                    .checked_div(i64::from(height).max(1))
                    .unwrap_or(0);
                if aspect_height > usable_height && contained_width < line_height.saturating_mul(6)
                {
                    aspect_height
                } else {
                    aspect_height.min(usable_height)
                }
            })
            .unwrap_or(0);
        let height = text_height
            .max(block_height)
            .max(table_height)
            .max(media_height)
            .saturating_add(region.margins.top)
            .saturating_add(region.margins.bottom)
            .max(line_height);
        let measured = Measured {
            height,
            width,
            font_size,
            font_risk,
        };
        self.cache.entry(key).or_default().dimensions = Some(measured);
        Ok(measured)
    }

    pub(crate) fn table_row_heights(
        &mut self,
        node: &SemanticNode,
        slice: FragmentSlice,
        region: &TemplateRegion,
        frame: EmuRect,
        font_size: u32,
        repeated: u32,
    ) -> Result<Vec<Emu>, MeasureError> {
        if self.measurements == self.limits.max_measurements {
            return Err(MeasureError::WorkLimit);
        }
        self.measurements += 1;
        let SemanticContent::Table(table) = &node.content else {
            return Ok(Vec::new());
        };
        let exact = region
            .text_levels
            .first()
            .and_then(|level| level.latin_typeface.as_deref())
            .and_then(|family| self.fonts.font(family))
            .or_else(|| {
                self.fonts
                    .default_family
                    .as_deref()
                    .and_then(|family| self.fonts.font(family))
            });
        let line_height = text_line_height(font_size).saturating_mul(i64::from(
            region
                .text_levels
                .first()
                .and_then(|level| level.line_spacing_percent)
                .unwrap_or(100_000),
        )) / 100_000;
        let width = frame
            .width
            .saturating_sub(region.margins.left)
            .saturating_sub(region.margins.right)
            .max(1);
        let columns = table_column_widths(table, slice, exact, width, font_size, line_height);
        let mut heights = visible_table_rows(table, slice, repeated)
            .map(|(row, header)| {
                let (font_size, line_height) = table_type_metrics(font_size, line_height, header);
                self.table_row_height(row, exact, &columns, region, font_size, line_height)
            })
            .collect::<Vec<_>>();
        if let Some(first) = heights.first_mut() {
            *first = first.saturating_add(region.margins.top);
        }
        if let Some(last) = heights.last_mut() {
            *last = last.saturating_add(region.margins.bottom);
        }
        Ok(heights)
    }

    fn table_row_height(
        &self,
        row: &wasmppt_deck::TableRow,
        exact: Option<&crate::FontFace>,
        columns: &[Emu],
        region: &TemplateRegion,
        font_size: u32,
        line_height: Emu,
    ) -> Emu {
        if self.inline_measurer.is_none() {
            return measured_table_row_height(row, exact, columns, font_size, line_height);
        }
        let cell_region = table_text_region(region);
        let lines = row
            .cells
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                let width = columns
                    .get(index)
                    .copied()
                    .unwrap_or(1)
                    .saturating_sub(2 * wasmppt_deck::TABLE_CELL_PADDING_X)
                    .max(1);
                wrapped_rich_lines(
                    &cell.content,
                    FragmentSlice::Whole,
                    width,
                    None,
                    &|text, range| self.inline_rich_advance(text, range, &cell_region, font_size),
                )
            })
            .max()
            .unwrap_or(1);
        line_height
            .saturating_mul(i64::from(lines))
            .saturating_add(2 * wasmppt_deck::TABLE_CELL_PADDING_Y)
    }

    pub(crate) fn inline_text_width(
        &mut self,
        node: &SemanticNode,
        slice: FragmentSlice,
        region: &TemplateRegion,
        font_size: u32,
    ) -> Emu {
        let key = MeasureKey {
            node: *node.id.as_bytes(),
            slice: slice.into(),
            role: region.role,
            region: *region.id.as_bytes(),
            width: 0,
            height: 0,
            font_size,
            repeat_table_header_rows: 0,
        };
        if let Some(width) = self.cache.get(&key).and_then(|value| value.advance) {
            return width;
        }
        let (text, _, _, _) = self.measure_content(node, slice);
        let trimmed = text.trim_start_matches(is_inline_soft_whitespace);
        let start = match slice {
            FragmentSlice::Text { start, .. } => start as usize,
            _ => 0,
        };
        let offset = start + text.len() - trimmed.len();
        let font = self.region_font(region);
        let code_font = self.fonts.font(wasmppt_deck::CODE_TYPEFACE);
        let mut line_start = offset;
        let width = trimmed
            .split('\n')
            .map(|line| {
                let width = match &node.content {
                    SemanticContent::Text(rich) => self.inline_rich_advance(
                        rich,
                        line_start..line_start + line.len(),
                        region,
                        font_size,
                    ),
                    SemanticContent::Code(_) => code_advance(line, code_font, font_size),
                    _ => text_advance(line, font, font_size),
                };
                line_start += line.len() + 1;
                width
            })
            .max()
            .unwrap_or(0)
            .max(1);
        if self.cached_advances < self.limits.max_measurements {
            self.cache.entry(key).or_default().advance = Some(width);
            self.cached_advances += 1;
        }
        width
    }

    pub(crate) fn inline_leading_space_width(
        &self,
        node: &SemanticNode,
        slice: FragmentSlice,
        region: &TemplateRegion,
        font_size: u32,
    ) -> Emu {
        let (text, _, _, _) = self.measure_content(node, slice);
        if !text.starts_with(is_inline_soft_whitespace) {
            return 0;
        }
        let start = match slice {
            FragmentSlice::Text { start, .. } => start as usize,
            _ => 0,
        };
        if let SemanticContent::Text(rich) = &node.content {
            self.inline_rich_advance(
                rich,
                start..start + text.chars().next().map_or(0, char::len_utf8),
                region,
                font_size,
            )
            .max(1)
        } else {
            text_advance(" ", self.region_font(region), font_size).max(1)
        }
    }

    fn inline_rich_advance(
        &self,
        text: &wasmppt_deck::RichText,
        range: std::ops::Range<usize>,
        region: &TemplateRegion,
        size: u32,
    ) -> Emu {
        use sha2::Digest;
        let font = self.region_font(region);
        let code_font = self.fonts.font(wasmppt_deck::CODE_TYPEFACE);
        let style = region.text_levels.first();
        let mut offset = 0;
        let mut advance = 0i64;
        for run in &text.runs {
            let end = offset + run.layout_text().len();
            let left = range.start.max(offset);
            let right = range.end.min(end);
            if left < right {
                let segment = &run.layout_text()[left - offset..right - offset];
                if let Some(math) = &run.math {
                    advance = advance.saturating_add(math.advance(font_size_to_emu(size)));
                    offset = end;
                    continue;
                }
                let code = run.marks.inline_code;
                let family = if code {
                    Some(wasmppt_deck::CODE_TYPEFACE)
                } else {
                    style.and_then(|level| level.latin_typeface.as_deref())
                };
                let style = crate::InlineTextStyle {
                    font_size: size,
                    typeface: self.inline_typeface(family),
                    bold: run.marks.bold || style.and_then(|level| level.bold).unwrap_or(false),
                    italic: run.marks.italic
                        || style.and_then(|level| level.italic).unwrap_or(false),
                };
                let cached = self.inline_advances.borrow().get(segment, style);
                let measured = cached.or_else(|| {
                    let width = self
                        .inline_measurer
                        .and_then(|measure| measure(segment, style))
                        .filter(|width| *width >= 0 && *width <= i64::from(i32::MAX))?;
                    self.inline_advances
                        .borrow_mut()
                        .insert(segment, style, width);
                    Some(width)
                });
                let width = measured.unwrap_or_else(|| {
                    if code {
                        code_advance(segment, code_font, size)
                    } else {
                        text_advance(segment, font, size)
                    }
                });
                self.inline_digest.borrow_mut().update(width.to_le_bytes());
                advance = advance.saturating_add(width);
            }
            offset = end;
            if offset >= range.end {
                break;
            }
        }
        advance
    }

    fn inline_typeface<'b>(&'b self, family: Option<&'b str>) -> Option<&'b str> {
        let family = family?;
        let Some(theme) = self.inline_theme else {
            return Some(family);
        };
        match family {
            "+mj-lt" => theme.major_fonts.latin.as_deref().or(Some("Arial")),
            "+mn-lt" => theme.minor_fonts.latin.as_deref().or(Some("Arial")),
            "+mj-ea" => theme.major_fonts.east_asian.as_deref().or(Some("Arial")),
            "+mn-ea" => theme.minor_fonts.east_asian.as_deref().or(Some("Arial")),
            "+mj-cs" => theme
                .major_fonts
                .complex_script
                .as_deref()
                .or(Some("Arial")),
            "+mn-cs" => theme
                .minor_fonts
                .complex_script
                .as_deref()
                .or(Some("Arial")),
            _ => Some(family),
        }
    }

    fn region_font(&self, region: &TemplateRegion) -> Option<&crate::FontFace> {
        region
            .text_levels
            .first()
            .and_then(|level| level.latin_typeface.as_deref())
            .and_then(|family| self.fonts.font(family))
            .or_else(|| {
                self.fonts
                    .default_family
                    .as_deref()
                    .and_then(|family| self.fonts.font(family))
            })
    }

    pub(crate) fn intrinsic_size(&self, node: &SemanticNode) -> Option<PixelSize> {
        let resource_id = match &node.content {
            SemanticContent::Image(image) => image.resource_id,
            SemanticContent::Svg(svg) => svg.resource_id,
            _ => return None,
        };
        self.resources.get(&resource_id).copied()
    }

    fn measure_content(
        &self,
        node: &SemanticNode,
        slice: FragmentSlice,
    ) -> (String, u32, u32, Option<(u32, u32)>) {
        let mut measured = measure_content(node, slice);
        let resource_id = match &node.content {
            SemanticContent::Image(image) => Some(image.resource_id),
            SemanticContent::Svg(svg) => Some(svg.resource_id),
            _ => None,
        };
        if let Some(size) = resource_id.and_then(|id| self.resources.get(&id).copied()) {
            measured.3 = Some((size.width, size.height));
        }
        measured
    }
}

// Composition intentionally clears template bold on generated table cells.
fn table_text_region(region: &TemplateRegion) -> TemplateRegion {
    let mut cell = region.clone();
    if let Some(level) = cell.text_levels.first_mut() {
        level.bold = Some(false);
    }
    cell
}

fn measured_table_row_height(
    row: &wasmppt_deck::TableRow,
    font: Option<&crate::FontFace>,
    column_widths: &[Emu],
    font_size: u32,
    line_height: Emu,
) -> Emu {
    let lines = row
        .cells
        .iter()
        .enumerate()
        .map(|(index, cell)| {
            let text = cell.content.layout_text();
            let column_width = column_widths
                .get(index)
                .copied()
                .unwrap_or(1)
                .saturating_sub(2 * wasmppt_deck::TABLE_CELL_PADDING_X)
                .max(1);
            if cell.content.runs.iter().any(|run| run.math.is_some()) {
                return rich_lines(
                    &cell.content,
                    FragmentSlice::Whole,
                    column_width,
                    font,
                    None,
                    font_size,
                    None,
                );
            }
            font.and_then(|face| {
                shaped_lines(
                    face.bytes.as_ref(),
                    face.face_index,
                    &text,
                    column_width,
                    font_size,
                )
            })
            .unwrap_or_else(|| approximate_lines(&text, column_width, font_size))
        })
        .max()
        .unwrap_or(1);
    // One measured line per wrapped line, plus the cell's 5 pt top/bottom
    // padding. Reserving an extra whole line made short table rows too loose.
    line_height
        .saturating_mul(i64::from(lines))
        .saturating_add(2 * wasmppt_deck::TABLE_CELL_PADDING_Y)
}

fn visible_table_rows(
    table: &wasmppt_deck::TableContent,
    slice: FragmentSlice,
    repeated: u32,
) -> impl Iterator<Item = (&wasmppt_deck::TableRow, bool)> {
    let (start, end) = match slice {
        FragmentSlice::Whole => (0, table.rows.len()),
        FragmentSlice::TableRows { start, end } => (start as usize, end as usize),
        _ => (0, 0),
    };
    let body = if start <= end && end <= table.rows.len() {
        start..end
    } else {
        0..0
    };
    (0..(repeated.min(table.header_rows) as usize).min(table.rows.len()))
        .chain(body)
        .filter_map(|index| {
            table
                .rows
                .get(index)
                .map(|row| (row, index < table.header_rows as usize))
        })
}

fn table_type_metrics(body_size: u32, body_line_height: Emu, header: bool) -> (u32, Emu) {
    let size = wasmppt_deck::table_row_font_size(body_size, header);
    (
        size,
        body_line_height.saturating_mul(i64::from(size)) / i64::from(body_size.max(1)),
    )
}

fn measure_table_rows(
    table: &wasmppt_deck::TableContent,
    slice: FragmentSlice,
    repeated: u32,
    row_height: &dyn Fn(&wasmppt_deck::TableRow, bool) -> Emu,
) -> Emu {
    visible_table_rows(table, slice, repeated)
        .map(|(row, header)| row_height(row, header))
        .fold(0, Emu::saturating_add)
}

fn measure_width_demand(
    node: &SemanticNode,
    slice: FragmentSlice,
    fonts: (Option<&crate::FontFace>, Option<&crate::FontFace>),
    font_size: u32,
    line_height: Emu,
    aspect: Option<(u32, u32)>,
) -> WidthDemand {
    let (font, code_font) = fonts;
    if let SemanticContent::Table(table) = &node.content {
        return table_width_demand(table, slice, font, font_size, line_height);
    }
    if let Some((width, height)) = aspect {
        if node.role == SemanticRole::DisplayMath {
            let natural = display_math_natural_size(PixelSize { width, height }, font_size);
            return WidthDemand {
                min: natural.width,
                preferred: natural.width,
                max: natural.width,
            };
        }
        let min = line_height.saturating_mul(6);
        let preferred = min
            .saturating_mul(i64::from(width))
            .checked_div(i64::from(height).max(1))
            .unwrap_or(min)
            .max(min);
        return WidthDemand {
            min,
            preferred,
            max: preferred.saturating_mul(2),
        };
    }
    match &node.content {
        SemanticContent::Text(text) => {
            marked_width_demand(text, slice, font, code_font, font_size, line_height)
        }
        SemanticContent::Code(_) => {
            let (text, _, _, _) = measure_content(node, slice);
            width_demand(&text, line_height, &|range| {
                code_advance(&text[range], code_font, font_size)
            })
        }
        SemanticContent::List(list) => {
            let (start, end) = match slice {
                FragmentSlice::ListItems { start, end } => (start as usize, end as usize),
                _ => (0, list.items.len()),
            };
            list_width_demand(
                list.items.get(start..end).unwrap_or(&[]),
                fonts,
                font_size,
                line_height,
            )
        }
        _ => {
            let (text, _, _, _) = measure_content(node, slice);
            text_width_demand(&text, font, font_size, line_height)
        }
    }
}

pub(crate) fn display_math_natural_size(size: PixelSize, font_size: u32) -> EmuSize {
    let scaled = |pixels: u32| {
        i64::from(pixels)
            .saturating_mul(CSS_PIXEL_EMU)
            .saturating_mul(i64::from(font_size))
            / i64::from(MATH_SVG_BASE_FONT_SIZE)
    };
    EmuSize {
        width: scaled(size.width).max(1),
        height: scaled(size.height).max(1),
    }
}

pub(crate) fn text_line_height(font_size: u32) -> Emu {
    font_size_to_emu(font_size).saturating_mul(6) / 5
}

fn table_width_demand(
    table: &wasmppt_deck::TableContent,
    _slice: FragmentSlice,
    font: Option<&crate::FontFace>,
    font_size: u32,
    line_height: Emu,
) -> WidthDemand {
    table_width_demand_by(table, line_height, &|text, header| {
        let (font_size, line_height) = table_type_metrics(font_size, line_height, header);
        if text.runs.iter().any(|run| run.math.is_some()) {
            width_demand(&text.layout_text(), line_height, &|range| {
                rich_advance(text, range, font, None, font_size)
            })
        } else {
            text_width_demand(&text.layout_text(), font, font_size, line_height)
        }
    })
}

fn table_width_demand_by(
    table: &wasmppt_deck::TableContent,
    line_height: Emu,
    measure: &dyn Fn(&wasmppt_deck::RichText, bool) -> WidthDemand,
) -> WidthDemand {
    let mut minimums = vec![line_height.saturating_mul(2); table.columns.len()];
    let mut preferred = minimums.clone();
    for (row_index, row) in table.rows.iter().enumerate() {
        for (index, cell) in row.cells.iter().enumerate() {
            if index >= minimums.len() {
                continue;
            }
            let demand = measure(&cell.content, row_index < table.header_rows as usize);
            minimums[index] = minimums[index].max(demand.min);
            preferred[index] = preferred[index].max(demand.preferred);
        }
    }
    let weights = wasmppt_deck::table_column_weights(table);
    let weight_sum = weights.iter().copied().sum::<u64>();
    // Invert the actual column allocation so each column gets its measured text
    // demand plus padding. A sum alone can starve a narrow weighted column.
    let required = |demands: &[Emu]| -> Emu {
        demands
            .iter()
            .zip(&weights)
            .map(|(demand, weight)| {
                let padded = demand
                    .saturating_add(2 * wasmppt_deck::TABLE_CELL_PADDING_X)
                    .max(1);
                let numerator = (padded - 1) as u128 * u128::from(weight_sum);
                i64::try_from(numerator.div_ceil(u128::from((*weight).max(1))))
                    .unwrap_or(i64::MAX)
                    .saturating_add(weights.len() as i64)
            })
            .max()
            .unwrap_or(1)
    };
    let preferred = required(&preferred);
    WidthDemand {
        min: required(&minimums),
        preferred,
        max: preferred.saturating_mul(2),
    }
}

fn table_column_widths(
    table: &wasmppt_deck::TableContent,
    _slice: FragmentSlice,
    _font: Option<&crate::FontFace>,
    available: Emu,
    _font_size: u32,
    _line_height: Emu,
) -> Vec<Emu> {
    wasmppt_deck::table_column_widths(table, available)
        .unwrap_or_else(|| vec![1; table.columns.len()])
}

fn text_width_demand(
    text: &str,
    font: Option<&crate::FontFace>,
    font_size: u32,
    line_height: Emu,
) -> WidthDemand {
    width_demand(text, line_height, &|range| {
        text_advance(&text[range], font, font_size)
    })
}

fn text_advance(text: &str, font: Option<&crate::FontFace>, font_size: u32) -> Emu {
    font.and_then(|face| shaped_advance(&face.bytes, face.face_index, text, font_size))
        .unwrap_or_else(|| approximate_inline_text_advance(text, font_size))
}

fn approximate_inline_text_advance(text: &str, font_size: u32) -> Emu {
    let units = text.chars().fold(0i64, |total, character| {
        let width = if character.is_whitespace() {
            250
        } else if matches!(
            character,
            'i' | 'j' | 'l' | 'I' | '|' | '!' | '.' | ',' | ':' | ';' | '\'' | '`'
        ) {
            280
        } else if matches!(
            character,
            'f' | 'r' | 't' | '(' | ')' | '[' | ']' | '{' | '}' | '-' | '/'
        ) {
            360
        } else if matches!(character, 'm' | 'w' | 'M' | 'W' | '@' | '%' | '&') {
            850
        } else if character.is_ascii_uppercase() {
            650
        } else if character.is_ascii_lowercase() {
            520
        } else if character.is_ascii_digit() {
            560
        } else if character.is_ascii_punctuation() {
            400
        } else {
            1_000
        };
        total.saturating_add(width)
    });
    font_size_to_emu(font_size).saturating_mul(units) / 1_000
}

fn is_inline_soft_whitespace(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\r')
}

impl From<FragmentSlice> for SliceKey {
    fn from(slice: FragmentSlice) -> Self {
        match slice {
            FragmentSlice::Whole => Self::Whole,
            FragmentSlice::Text { start, end } => Self::Text(start, end),
            FragmentSlice::ListItems { start, end } => Self::List(start, end),
            FragmentSlice::TableRows { start, end } => Self::Table(start, end),
            FragmentSlice::CodeLines { start, end } => Self::Code(start, end),
        }
    }
}

fn measure_content(
    node: &SemanticNode,
    slice: FragmentSlice,
) -> (String, u32, u32, Option<(u32, u32)>) {
    match (&node.content, slice) {
        (SemanticContent::Text(text), FragmentSlice::Whole) => (text.layout_text(), 0, 0, None),
        (SemanticContent::Text(text), FragmentSlice::Text { start, end }) => {
            let text = text.layout_text();
            (
                text.get(start as usize..end as usize)
                    .unwrap_or("")
                    .to_owned(),
                0,
                0,
                None,
            )
        }
        (SemanticContent::List(list), FragmentSlice::Whole) => (
            list_text(list, 0, list.items.len() as u32),
            list_block_count(list, 0, list.items.len() as u32),
            0,
            None,
        ),
        (SemanticContent::List(list), FragmentSlice::ListItems { start, end }) => (
            list_text(list, start, end),
            list_block_count(list, start, end),
            0,
            None,
        ),
        (SemanticContent::Table(table), FragmentSlice::Whole) => {
            (String::new(), 0, table.rows.len() as u32, None)
        }
        (SemanticContent::Table(_), FragmentSlice::TableRows { start, end }) => {
            (String::new(), 0, end.saturating_sub(start), None)
        }
        (SemanticContent::Code(code), FragmentSlice::Whole) => (code.code.clone(), 0, 0, None),
        (SemanticContent::Code(code), FragmentSlice::CodeLines { start, end }) => {
            let text = (start..end)
                .map(|line| code_line(&code.code, line))
                .collect::<String>();
            (text, 0, 0, None)
        }
        (SemanticContent::Image(_), _) | (SemanticContent::Svg(_), _) => {
            (String::new(), 0, 0, Some((16, 9)))
        }
        (SemanticContent::Chart(_), _) => (String::new(), 0, 0, Some((4, 3))),
        _ => (String::new(), 1, 0, None),
    }
}

fn list_text(list: &wasmppt_deck::ListContent, start: u32, end: u32) -> String {
    let mut lines = Vec::new();
    for item in list.items.get(start as usize..end as usize).unwrap_or(&[]) {
        collect_list_item_text(item, &mut lines);
    }
    lines.join("\n")
}

fn collect_list_item_text(item: &wasmppt_deck::ListItem, output: &mut Vec<String>) {
    output.extend(item.blocks.iter().filter_map(|node| match &node.content {
        SemanticContent::Text(text) => Some(text.layout_text()),
        SemanticContent::Code(code) => Some(code.code.clone()),
        _ => None,
    }));
    for children in &item.children {
        for child in &children.items {
            collect_list_item_text(child, output);
        }
    }
}

fn list_width_demand(
    items: &[wasmppt_deck::ListItem],
    fonts: (Option<&crate::FontFace>, Option<&crate::FontFace>),
    size: u32,
    line_height: Emu,
) -> WidthDemand {
    let mut demand = WidthDemand::default();
    let mut include = |next: WidthDemand| {
        demand.min = demand.min.max(next.min);
        demand.preferred = demand.preferred.max(next.preferred);
        demand.max = demand.max.max(next.max);
    };
    for item in items {
        for block in &item.blocks {
            include(measure_width_demand(
                block,
                FragmentSlice::Whole,
                fonts,
                size,
                line_height,
                None,
            ));
        }
        for child in &item.children {
            include(list_width_demand(&child.items, fonts, size, line_height));
        }
    }
    demand
}

fn last_list_item_spacing(
    items: &[wasmppt_deck::ListItem],
    region: &TemplateRegion,
    level: u8,
) -> Emu {
    let Some(last) = items.last() else {
        return 0;
    };
    if let Some(child) = last
        .children
        .iter()
        .rev()
        .find(|list| !list.items.is_empty())
    {
        last_list_item_spacing(&child.items, region, level.saturating_add(1))
    } else {
        font_size_to_emu(wasmppt_deck::list_item_space_after(region, level))
    }
}

fn list_item_spacing(items: &[wasmppt_deck::ListItem], region: &TemplateRegion, level: u8) -> Emu {
    let spacing = font_size_to_emu(wasmppt_deck::list_item_space_after(region, level));
    items.iter().fold(0i64, |total, item| {
        item.children
            .iter()
            .fold(total.saturating_add(spacing), |total, child| {
                total.saturating_add(list_item_spacing(
                    &child.items,
                    region,
                    level.saturating_add(1),
                ))
            })
    })
}

fn list_lines(
    items: &[wasmppt_deck::ListItem],
    level: u8,
    ordered: bool,
    start: u32,
    lines: &impl Fn(&SemanticNode, FragmentSlice, u8, Option<&str>) -> u32,
) -> u32 {
    items.iter().enumerate().fold(0u32, |total, (index, item)| {
        let prefix = if ordered {
            format!("{}. ", start.saturating_add(index as u32))
        } else {
            "• ".to_owned()
        };
        let paragraphs = item
            .blocks
            .iter()
            .enumerate()
            .map(|(index, block)| {
                lines(
                    block,
                    FragmentSlice::Whole,
                    level,
                    (index == 0).then_some(prefix.as_str()),
                )
            })
            .fold(0, u32::saturating_add)
            .max(1);
        item.children
            .iter()
            .fold(total.saturating_add(paragraphs), |total, child| {
                total.saturating_add(list_lines(
                    &child.items,
                    level.saturating_add(1),
                    child.ordered,
                    child.start,
                    lines,
                ))
            })
    })
}

fn list_block_count(list: &wasmppt_deck::ListContent, start: u32, end: u32) -> u32 {
    list.items
        .get(start as usize..end as usize)
        .unwrap_or(&[])
        .iter()
        .map(list_item_block_count)
        .fold(0, u32::saturating_add)
}

fn list_item_block_count(item: &wasmppt_deck::ListItem) -> u32 {
    item.children.iter().fold(1u32, |count, children| {
        children.items.iter().fold(count, |count, child| {
            count.saturating_add(list_item_block_count(child))
        })
    })
}

fn shaped_lines(
    bytes: &[u8],
    face_index: u32,
    text: &str,
    width: Emu,
    font_size: u32,
) -> Option<u32> {
    wrapped_lines(text, width, &|range| {
        shaped_advance(bytes, face_index, &text[range], font_size)
    })
}

#[inline(never)]
fn shaped_advance(bytes: &[u8], face_index: u32, text: &str, font_size: u32) -> Option<Emu> {
    let shaped = shape(
        bytes,
        text,
        ShapeOptions {
            face_index,
            ..ShapeOptions::default()
        },
    )
    .ok()?;
    let units = i64::from(shaped.units_per_em).max(1);
    Some(shaped.glyphs.iter().fold(0i64, |total, glyph| {
        total.saturating_add(
            i64::from(glyph.x_advance.abs()).saturating_mul(font_size_to_emu(font_size)) / units,
        )
    }))
}

fn approximate_lines(text: &str, width: Emu, font_size: u32) -> u32 {
    wrapped_lines(text, width, &|range| {
        Some(approximate_inline_text_advance(&text[range], font_size))
    })
    .unwrap_or(1)
}

// Word/UAX #14 boundaries are wrapping opportunities, not permission to pack arbitrary glyphs.
// Only a token wider than the entire line may use the emergency character fallback.
// Share this loop across body, rich-run, and code metrics instead of duplicating it in Wasm.
#[inline(never)]
fn wrapped_lines(
    text: &str,
    width: Emu,
    measure: &dyn Fn(std::ops::Range<usize>) -> Option<Emu>,
) -> Option<u32> {
    wrapped_lines_with_continuation(text, width, width, measure)
}

fn wrapped_lines_with_continuation(
    text: &str,
    first_width: Emu,
    continuation_width: Emu,
    measure: &dyn Fn(std::ops::Range<usize>) -> Option<Emu>,
) -> Option<u32> {
    let mut lines = 0u32;
    let mut line_start = 0usize;
    for line in text.split_terminator('\n') {
        let mut width = if lines == 0 {
            first_width
        } else {
            continuation_width
        }
        .max(1);
        let mut count = 1u32;
        let mut advance = 0i64;
        let mut start = 0usize;
        for opportunity in line_breaks(line, line.len()).ok()? {
            let end = opportunity.offset as usize;
            // Canvas keeps punctuation inside an ASCII word (paths, slash compounds,
            // hyphenated words) together. UAX #14 permits additional breaks there.
            // Use their common conservative boundary so editable boxes cannot paint
            // more rows than the source-owned allocation, with or without exact fonts.
            if end < line.len()
                && line.as_bytes()[end - 1].is_ascii_graphic()
                && line.as_bytes()[end].is_ascii_graphic()
            {
                continue;
            }
            let token_start = line_start + start;
            let token = &line[start..end];
            start = end;
            let word = token.trim_end_matches(is_inline_soft_whitespace);
            let trailing = &token[word.len()..];
            let token_width = measure(token_start..token_start + word.len())?;
            if advance > 0 && advance.saturating_add(token_width) > width {
                count = count.saturating_add(1);
                width = continuation_width.max(1);
                advance = 0;
            }
            if token_width <= width {
                advance = advance.saturating_add(token_width);
            } else {
                for (offset, character) in word.char_indices() {
                    let character_width =
                        measure(token_start + offset..token_start + offset + character.len_utf8())?;
                    if advance > 0 && advance.saturating_add(character_width) > width {
                        count = count.saturating_add(1);
                        width = continuation_width.max(1);
                        advance = 0;
                    }
                    advance = advance.saturating_add(character_width);
                }
            }
            let whitespace = measure(token_start + word.len()..line_start + end)?;
            if !trailing.is_empty() && advance > 0 {
                if advance.saturating_add(whitespace) > width {
                    // A trailing space ends the current line but does not create an empty final line.
                    advance = width;
                } else {
                    advance = advance.saturating_add(whitespace);
                }
            }
        }
        lines = lines.saturating_add(count);
        line_start += line.len() + 1;
    }
    Some(lines.max(1))
}

fn uses_code(node: &SemanticNode) -> bool {
    match &node.content {
        SemanticContent::Code(_) => true,
        SemanticContent::Text(text) => text.runs.iter().any(|run| run.marks.inline_code),
        SemanticContent::List(list) => list.items.iter().any(|item| {
            item.blocks.iter().any(uses_code) || item.children.iter().any(list_uses_code)
        }),
        _ => false,
    }
}

fn list_uses_code(list: &wasmppt_deck::ListContent) -> bool {
    list.items
        .iter()
        .any(|item| item.blocks.iter().any(uses_code) || item.children.iter().any(list_uses_code))
}

fn code_advance(text: &str, font: Option<&crate::FontFace>, size: u32) -> Emu {
    font.map_or_else(
        || {
            let units = text.chars().fold(0i64, |total, character| {
                total.saturating_add(if character.is_ascii() { 600 } else { 1_000 })
            });
            font_size_to_emu(size).saturating_mul(units) / 1_000
        },
        |font| text_advance(text, Some(font), size),
    )
}

fn rich_advance(
    text: &wasmppt_deck::RichText,
    range: std::ops::Range<usize>,
    font: Option<&crate::FontFace>,
    code_font: Option<&crate::FontFace>,
    size: u32,
) -> Emu {
    let mut offset = 0usize;
    let mut advance = 0i64;
    for run in &text.runs {
        let end = offset + run.layout_text().len();
        let left = range.start.max(offset);
        let right = range.end.min(end);
        if left < right {
            let segment = &run.layout_text()[left - offset..right - offset];
            advance = advance.saturating_add(if let Some(math) = &run.math {
                math.advance(font_size_to_emu(size))
            } else if run.marks.inline_code {
                code_advance(segment, code_font, size)
            } else {
                text_advance(segment, font, size)
            });
        }
        offset = end;
        if offset >= range.end {
            break;
        }
    }
    advance
}

fn marked_width_demand(
    text: &wasmppt_deck::RichText,
    slice: FragmentSlice,
    font: Option<&crate::FontFace>,
    code_font: Option<&crate::FontFace>,
    size: u32,
    line_height: Emu,
) -> WidthDemand {
    let plain = text.layout_text();
    let (start, end) = match slice {
        FragmentSlice::Text { start, end } => (start as usize, end as usize),
        _ => (0, plain.len()),
    };
    let selected = plain.get(start..end).unwrap_or("");
    width_demand(selected, line_height, &|range| {
        rich_advance(
            text,
            start + range.start..start + range.end,
            font,
            code_font,
            size,
        )
    })
}

// Body, rich-run, code, and table demand share one scan and their own metric callback.
#[inline(never)]
fn width_demand(
    text: &str,
    line_height: Emu,
    advance: &dyn Fn(std::ops::Range<usize>) -> Emu,
) -> WidthDemand {
    let mut min = line_height.saturating_mul(2);
    let mut preferred = min;
    let mut offset = 0;
    for line in text.split('\n') {
        preferred = preferred.max(advance(offset..offset + line.len()));
        // Use the same Unicode opportunities as wrapping. Whitespace-only tokenization
        // incorrectly treats a Korean/CJK caption as one unbreakable Latin word.
        let mut start = 0;
        if let Ok(opportunities) = line_breaks(line, line.len()) {
            for opportunity in opportunities {
                let end = opportunity.offset as usize;
                let word = line[start..end].trim_end_matches(is_inline_soft_whitespace);
                min = min.max(advance(offset + start..offset + start + word.len()));
                start = end;
            }
        } else {
            min = min.max(advance(offset..offset + line.len()));
        }
        offset += line.len() + 1;
    }
    WidthDemand {
        min,
        preferred: preferred.max(min),
        max: preferred.max(min).saturating_mul(2),
    }
}

fn rich_lines(
    text: &wasmppt_deck::RichText,
    slice: FragmentSlice,
    width: Emu,
    font: Option<&crate::FontFace>,
    code_font: Option<&crate::FontFace>,
    size: u32,
    prefix: Option<(&str, Emu)>,
) -> u32 {
    wrapped_rich_lines(text, slice, width, prefix, &|rich, range| {
        rich_advance(rich, range, font, code_font, size)
    })
}

fn wrapped_rich_lines(
    text: &wasmppt_deck::RichText,
    slice: FragmentSlice,
    width: Emu,
    prefix: Option<(&str, Emu)>,
    advance: &dyn Fn(&wasmppt_deck::RichText, std::ops::Range<usize>) -> Emu,
) -> u32 {
    let prefixed = prefix.map(|(label, _)| {
        let mut value = text.clone();
        value.runs.insert(
            0,
            wasmppt_deck::RichTextRun {
                math: None,
                text: label.to_owned(),
                marks: text
                    .runs
                    .first()
                    .map_or_else(Default::default, |run| run.marks),
                hyperlink: None,
            },
        );
        value
    });
    let text = prefixed.as_ref().unwrap_or(text);
    let extra = prefix.map_or(0, |(label, minimum)| {
        minimum.saturating_sub(advance(text, 0..label.len())).max(0)
    });
    let plain = text.layout_text();
    let (start, end) = match slice {
        FragmentSlice::Text { start, end } => (start as usize, end as usize),
        _ => (0, plain.len()),
    };
    let selected = plain.get(start..end).unwrap_or("");
    let continuation_width = width
        .saturating_sub(prefix.map_or(0, |(_, minimum)| minimum))
        .max(1);
    let lines = wrapped_lines_with_continuation(selected, width, continuation_width, &|range| {
        Some(
            advance(text, start + range.start..start + range.end)
                .saturating_add(if range.start == 0 { extra } else { 0 }),
        )
    })
    .unwrap_or(1);
    let mut offset = 0;
    let mut extra_lines = 0u32;
    for run in &text.runs {
        if let Some(math) = &run.math {
            if (start..end).contains(&offset) {
                extra_lines =
                    extra_lines.saturating_add(math.height.div_ceil(1200).saturating_sub(1));
            }
        }
        offset += run.layout_text().len();
    }
    lines.saturating_add(extra_lines)
}

fn font_size_to_emu(font_size: u32) -> Emu {
    i64::from(font_size).saturating_mul(EMU_PER_POINT) / 100
}

fn default_font_size(role: SemanticRole) -> u32 {
    match role {
        SemanticRole::Title | SemanticRole::Statement => 3_600,
        SemanticRole::Subtitle | SemanticRole::Section => 2_800,
        SemanticRole::Code => 1_600,
        _ => 2_000,
    }
}

#[cfg(test)]
mod tests {
    use wasmppt_deck::{
        DeckResource, ListContent, ListItem, ResourceKind, RichText, RichTextRun, SourceRange,
        TableCell, TableColumn, TableColumnAlignment, TableContent, TableRow, TextMarks,
    };

    use super::*;

    fn id(value: u8) -> StableId {
        StableId::from_bytes([value; 16])
    }

    fn source() -> SourceRange {
        SourceRange::new("slides.md", 0, 1)
    }

    fn rich(text: &str) -> RichText {
        RichText {
            runs: vec![RichTextRun {
                math: None,
                text: text.to_owned(),
                marks: TextMarks::default(),
                hyperlink: None,
            }],
        }
    }

    fn resource(
        kind: ResourceKind,
        media_type: &str,
        bytes: Vec<u8>,
        hint: Option<PixelSize>,
    ) -> DeckResource {
        DeckResource {
            id: id(1),
            kind,
            media_type: media_type.to_owned(),
            bytes: bytes.into(),
            intrinsic_size: hint,
        }
    }

    #[test]
    fn headers_and_repeated_headers_measure_at_the_composed_smaller_size() {
        let mut node = super::super::tests::table_node(4, 2, 1);
        if let SemanticContent::Table(table) = &mut node.content {
            table.rows[0].cells[0].content.runs[0].text = "ABCD".into();
            table.rows[1].cells[0].content.runs[0].text = "E".into();
        }
        let spec = super::super::tests::spec(vec![node]);
        let fonts = crate::FontCatalog::default();
        let limits = crate::PlannerLimits::default();
        let template = super::super::tests::template(5_000_000);
        let region = &template.regions[1];
        let host = |text: &str, style: crate::InlineTextStyle<'_>| {
            Some(text.chars().count() as i64 * i64::from(style.font_size) * 100)
        };
        let mut measurer = Measurer::new(&fonts, &spec, &limits);
        measurer.inline_measurer = Some(&host);
        let node = &spec.logical_slides[0].nodes[0];
        let narrow = EmuRect {
            width: 780_000 + 2 * wasmppt_deck::TABLE_CELL_PADDING_X,
            ..region.frame
        };
        let expected = vec![
            text_line_height(1900) + 2 * wasmppt_deck::TABLE_CELL_PADDING_Y,
            text_line_height(2000) + 2 * wasmppt_deck::TABLE_CELL_PADDING_Y,
        ];
        for (slice, repeated) in [
            (FragmentSlice::Whole, 0),
            (FragmentSlice::TableRows { start: 1, end: 2 }, 1),
        ] {
            let rows = measurer
                .table_row_heights(node, slice, region, narrow, 2000, repeated)
                .unwrap();
            assert_eq!(rows, expected);
            let measured = measurer
                .measure(node, slice, region, narrow, 2000, repeated)
                .unwrap();
            assert_eq!(measured.height, rows.iter().sum());
        }
    }

    #[test]
    fn table_width_and_wrapped_rows_use_the_same_host_advances_as_body_text() {
        let mut node = super::super::tests::table_node(4, 1, 0);
        if let SemanticContent::Table(table) = &mut node.content {
            table.rows[0].cells[0].content.runs[0].text = "Control".into();
        }
        let spec = super::super::tests::spec(vec![node]);
        let fonts = crate::FontCatalog::default();
        let limits = crate::PlannerLimits::default();
        let template = super::super::tests::template(5_000_000);
        let region = &template.regions[1];
        let host = |text: &str, style: crate::InlineTextStyle<'_>| {
            Some(text.chars().count() as i64 * i64::from(style.font_size) * 127)
        };
        let mut measurer = Measurer::new(&fonts, &spec, &limits);
        measurer.inline_measurer = Some(&host);
        let node = &spec.logical_slides[0].nodes[0];
        let measured = measurer
            .measure(node, FragmentSlice::Whole, region, region.frame, 2000, 0)
            .unwrap();
        assert!(
            measured.width.preferred >= 7 * 2000 * 127 + 2 * wasmppt_deck::TABLE_CELL_PADDING_X
        );
        let narrow = EmuRect {
            width: 1_000_000,
            ..region.frame
        };
        let measured = measurer
            .measure(node, FragmentSlice::Whole, region, narrow, 2000, 0)
            .unwrap();
        assert!(
            measured.height >= 3 * text_line_height(2000) + 2 * wasmppt_deck::TABLE_CELL_PADDING_Y
        );
        let rows = measurer
            .table_row_heights(node, FragmentSlice::Whole, region, narrow, 2000, 0)
            .unwrap();
        assert_eq!(rows.iter().sum::<i64>(), measured.height);
    }

    #[test]
    fn overlapping_list_candidates_share_host_advances_within_a_planning_pass() {
        let mut node = super::super::tests::list_node(4, 31);
        if let SemanticContent::List(list) = &mut node.content {
            for item in &mut list.items {
                if let SemanticContent::Text(text) = &mut item.blocks[0].content {
                    text.runs[0].text = "Purpose 안녕하세요?".into();
                }
            }
        }
        let spec = super::super::tests::spec(vec![node]);
        let fonts = crate::FontCatalog::default();
        let limits = crate::PlannerLimits::default();
        let template = super::super::tests::template(5_000_000);
        let region = &template.regions[1];
        let calls = std::cell::Cell::new(0usize);
        let host = |text: &str, style: crate::InlineTextStyle<'_>| {
            calls.set(calls.get() + 1);
            Some(text.chars().count() as i64 * i64::from(style.font_size) * 64)
        };
        let mut measurer = Measurer::new(&fonts, &spec, &limits);
        measurer.inline_measurer = Some(&host);
        for end in 2..=31 {
            let measured = measurer
                .measure(
                    &spec.logical_slides[0].nodes[0],
                    FragmentSlice::ListItems { start: 0, end },
                    region,
                    region.frame,
                    2000,
                    0,
                )
                .unwrap();
            assert!(measured.height > 0);
        }
        assert!(
            calls.get() < 64,
            "repeated candidate text caused {} host measurements",
            calls.get()
        );
    }

    #[test]
    fn wrapped_list_rows_use_the_hanging_text_width_after_the_marker_row() {
        let count = wrapped_lines_with_continuation("• alpha beta gamma", 10, 6, &|range| {
            Some("• alpha beta gamma"[range].chars().count() as i64)
        });
        assert_eq!(count, Some(3));
    }

    #[test]
    fn narrow_list_measurement_includes_the_visible_bullet_before_its_text() {
        let mut node = super::super::tests::list_node(4, 2);
        if let SemanticContent::List(list) = &mut node.content {
            for item in &mut list.items {
                if let SemanticContent::Text(text) = &mut item.blocks[0].content {
                    text.runs[0].text = "Observation 1".into();
                }
            }
        }
        let spec = super::super::tests::spec(vec![node]);
        let fonts = crate::FontCatalog::default();
        let limits = crate::PlannerLimits::default();
        let mut template = super::super::tests::template(5_000_000);
        template.regions[1].text_levels[0].margin_left = Some(0);
        template.regions[1].text_levels[0].indent = Some(0);
        let region = &template.regions[1];
        let mut measurer = Measurer::new(&fonts, &spec, &limits);
        let measured = measurer
            .measure(
                &spec.logical_slides[0].nodes[0],
                FragmentSlice::Whole,
                region,
                EmuRect {
                    width: 1_440_000,
                    ..region.frame
                },
                2000,
                0,
            )
            .unwrap();
        assert!(
            measured.height >= text_line_height(2000) * 6,
            "visible bullet and following words require six actual rows: {measured:?}"
        );
    }

    #[test]
    fn caption_typography_requires_both_semantic_role_and_template_opt_in() {
        use wasmppt_deck::{
            DeckLayoutOptions, DeckSpec, PlaceholderIdentity, PresentationPurpose, SplitPolicy,
            TemplateTextLevel, TextMargins,
        };

        let fonts = FontCatalog::default();
        let limits = PlannerLimits::default();
        let frame = EmuRect {
            x: 0,
            y: 0,
            width: 8_000_000,
            height: 3_000_000,
        };
        let mut region = TemplateRegion {
            id: id(30),
            layout_id: id(31),
            role: RegionRole::Body,
            placeholder: PlaceholderIdentity {
                kind: "body".to_owned(),
                index: 4,
            },
            frame,
            bleed_frame: None,
            generation_frame: Some(frame),
            minimum_font_size: 1_800,
            generation_style: Default::default(),
            list_text_levels: Vec::new(),
            margins: TextMargins::default(),
            text_levels: vec![TemplateTextLevel {
                font_size: Some(2_000),
                ..TemplateTextLevel::default()
            }],
            accepts: vec![SemanticRole::Caption, SemanticRole::Prose],
            required: false,
        };
        let mut node = SemanticNode {
            id: id(32),
            source: source(),
            role: SemanticRole::Caption,
            split: SplitPolicy::Never,
            content: SemanticContent::Text(rich("Research result")),
        };
        for purpose in [
            PresentationPurpose::Conference,
            PresentationPurpose::Seminar,
            PresentationPurpose::Handout,
        ] {
            let spec = DeckSpec {
                id: id(33),
                layout: DeckLayoutOptions {
                    presentation: purpose,
                    ..DeckLayoutOptions::default()
                },
                logical_slides: vec![],
                resources: vec![],
            };
            let mut measurer = Measurer::new(&fonts, &spec, &limits);
            let (_, body, floor, caption, _) = purpose.typography();
            let selected = measurer.font_size_for_role(&node, &region, body);
            assert_eq!(selected, caption);
            assert_eq!(measurer.floor_for_role(&node, &region, floor), caption);
            let measured = measurer
                .measure(&node, FragmentSlice::Whole, &region, frame, selected, 0)
                .expect("caption measurement");
            assert_eq!(measured.font_size, caption);
            assert_eq!(measured.height, text_line_height(caption));
            assert!(
                measured.font_risk,
                "fallback remains observable for captions"
            );

            for role in [
                SemanticRole::Prose,
                SemanticRole::List,
                SemanticRole::Table,
                SemanticRole::Credit,
            ] {
                node.role = role;
                assert_eq!(measurer.font_size_for_role(&node, &region, body), body);
                assert_eq!(
                    measurer.floor_for_role(&node, &region, floor),
                    region.minimum_font_size.max(floor),
                );
            }
            node.role = SemanticRole::Caption;
            region.generation_frame = None;
            assert_eq!(measurer.font_size_for_role(&node, &region, body), body);
            assert_eq!(
                measurer.floor_for_role(&node, &region, floor),
                region.minimum_font_size.max(floor),
            );
            region.generation_frame = Some(frame);
        }
    }

    #[test]
    fn cjk_minimum_width_uses_the_same_break_opportunities_as_wrapping() {
        let line_height = text_line_height(2_000);
        let caption = rich("한국어연구결과비교분석日本語実験結果");
        let demand = marked_width_demand(
            &caption,
            FragmentSlice::Whole,
            None,
            None,
            2_000,
            line_height,
        );
        assert!(demand.min < demand.preferred);
        assert!(
            rich_lines(
                &caption,
                FragmentSlice::Whole,
                demand.min,
                None,
                None,
                2_000,
                None,
            ) > 1,
        );
        let latin = "short longestword tiny";
        let demand = width_demand(latin, line_height, &|range| {
            approximate_inline_text_advance(&latin[range], 2_000)
        });
        assert_eq!(
            demand.min,
            approximate_inline_text_advance("longestword", 2_000).max(line_height * 2),
        );
    }

    #[test]
    fn code_and_inline_code_use_the_composed_monospace_width() {
        let em = font_size_to_emu(2_000);
        let mut text = rich("iiiiiiiiiiiiiiiiiiii");
        assert_eq!(
            rich_lines(&text, FragmentSlice::Whole, em * 6, None, None, 2_000, None),
            1
        );
        text.runs[0].marks.inline_code = true;
        assert_eq!(
            rich_lines(&text, FragmentSlice::Whole, em * 6, None, None, 2_000, None),
            2
        );
        assert_eq!(code_advance("iiii", None, 2_000), em * 24 / 10);
    }

    #[test]
    fn ascii_compounds_keep_the_canvas_word_boundary() {
        for word in [
            "technology/programming",
            "HCI/UX/design",
            "philosophy/ethics",
            "state-of-the-art",
        ] {
            let copy = format!("prefix {word} suffix");
            // Each word fits the lane on its own, but not beside its neighbour.
            let width = word.len().max(7) as i64;
            assert_eq!(
                wrapped_lines(&copy, width, &|range| Some(range.len() as i64)),
                Some(3),
                "{word}"
            );
        }
    }

    #[test]
    fn fallback_wrapping_preserves_words_and_full_width_characters() {
        let em = font_size_to_emu(2_000);
        assert_eq!(
            approximate_lines("aaaaaaaaa aaaaaaaaa aaaaaaaaa", em * 15 * 52 / 100, 2_000),
            3
        );
        assert_eq!(
            approximate_lines("日本語日本語日本語日本語", em * 4, 2_000),
            3
        );
    }

    #[test]
    fn display_math_uses_css_pixels_at_the_template_type_scale() {
        let source = PixelSize {
            width: 96,
            height: 24,
        };

        assert_eq!(
            display_math_natural_size(source, 1_200),
            EmuSize {
                width: 914_400,
                height: 228_600,
            }
        );
        assert_eq!(
            display_math_natural_size(source, 2_400),
            EmuSize {
                width: 1_828_800,
                height: 457_200,
            }
        );
    }

    #[test]
    fn derives_portrait_square_and_landscape_dimensions_from_bounded_bytes() {
        let mut png = vec![0; 24];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[12..16].copy_from_slice(b"IHDR");
        png[16..20].copy_from_slice(&600u32.to_be_bytes());
        png[20..24].copy_from_slice(&900u32.to_be_bytes());
        assert_eq!(
            inspect_media_size(&resource(
                ResourceKind::RasterImage,
                "image/png",
                png,
                Some(PixelSize {
                    width: 16,
                    height: 9,
                }),
            )),
            Some(PixelSize {
                width: 600,
                height: 900,
            })
        );

        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&512u16.to_le_bytes());
        gif.extend_from_slice(&512u16.to_le_bytes());
        assert_eq!(
            inspect_media_size(&resource(ResourceKind::RasterImage, "image/gif", gif, None,)),
            Some(PixelSize {
                width: 512,
                height: 512,
            })
        );

        let jpeg = vec![
            0xff, 0xd8, 0xff, 0xc0, 0x00, 0x07, 0x08, 0x01, 0x2c, 0x03, 0x20,
        ];
        assert_eq!(
            inspect_media_size(&resource(
                ResourceKind::RasterImage,
                "image/jpeg",
                jpeg,
                None,
            )),
            Some(PixelSize {
                width: 800,
                height: 300,
            })
        );

        assert_eq!(
            inspect_media_size(&resource(
                ResourceKind::Svg,
                "image/svg+xml",
                br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1600 900"/>"#.to_vec(),
                None,
            )),
            Some(PixelSize {
                width: 1600,
                height: 900,
            })
        );
    }

    #[test]
    fn table_demand_uses_cell_text_and_column_alignment() {
        let table = |alignment| TableContent {
            columns: vec![TableColumn {
                id: id(2),
                source: source(),
                alignment,
            }],
            header_rows: 0,
            rows: vec![TableRow {
                id: id(3),
                source: source(),
                cells: vec![TableCell {
                    id: id(4),
                    source: source(),
                    content: rich("a deliberately wide cell"),
                }],
            }],
        };
        let start = table_width_demand(
            &table(TableColumnAlignment::Start),
            FragmentSlice::Whole,
            None,
            2_000,
            300_000,
        );
        let end = table_width_demand(
            &table(TableColumnAlignment::End),
            FragmentSlice::Whole,
            None,
            2_000,
            300_000,
        );
        assert!(start.preferred > start.min);
        assert_eq!(
            end.preferred, start.preferred,
            "single-column alignment does not require extra width"
        );
    }

    #[test]
    fn one_list_slice_measures_its_nested_subtree_as_an_indivisible_item() {
        let nested = ListItem {
            id: id(6),
            source: source(),
            blocks: vec![SemanticNode {
                id: id(7),
                source: source(),
                role: SemanticRole::Prose,
                split: wasmppt_deck::SplitPolicy::Never,
                content: SemanticContent::Text(rich("child")),
            }],
            children: vec![],
        };
        let list = ListContent {
            ordered: false,
            start: 1,
            items: vec![ListItem {
                id: id(5),
                source: source(),
                blocks: vec![SemanticNode {
                    id: id(8),
                    source: source(),
                    role: SemanticRole::Prose,
                    split: wasmppt_deck::SplitPolicy::Never,
                    content: SemanticContent::Text(rich("parent")),
                }],
                children: vec![ListContent {
                    ordered: false,
                    start: 1,
                    items: vec![nested],
                }],
            }],
        };
        assert_eq!(list_text(&list, 0, 1), "parent\nchild");
        assert_eq!(list_block_count(&list, 0, 1), 2);
    }
}
