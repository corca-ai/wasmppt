use std::collections::{BTreeMap, BTreeSet};

use wasmppt_deck::{
    ChartContent, ChartKind, DeckSpec, EmuRect, EmuSize, FragmentSlice, HyperlinkKind, ListContent,
    PhysicalPage, PlannedFragment, PlannedRegion, RegionRole, RichText, RichTextRun,
    SemanticContent, SemanticNode, StableId, TableColumnAlignment, TableContent, TemplateLayout,
    TemplateRegion, TemplateTextColor, TemplateTextLevel, TemplateTheme,
};
use wasmppt_template::{ChartData, ChartSeriesData, EditableChartKind, build_editable_chart};

use crate::{
    ComposeError, ComposeErrorCode,
    media::{PreparedMedia, PreparedMediaKey},
    xml_attr, xml_text,
};

const OFFICE_REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

pub(crate) struct ComposedSlide {
    pub(crate) xml: Vec<u8>,
    pub(crate) relationships: Vec<u8>,
    pub(crate) parts: Vec<ComposedPart>,
}

pub(crate) struct ComposedPart {
    pub(crate) name: String,
    pub(crate) content_type: Option<&'static str>,
    pub(crate) bytes: Vec<u8>,
}

struct SlideWriter<'a> {
    xml: String,
    relationships: String,
    next_shape_id: u32,
    next_relationship_id: u32,
    parts: Vec<ComposedPart>,
    table_header_rules: Vec<(EmuRect, u32)>,
    nodes: &'a BTreeMap<StableId, &'a SemanticNode>,
    media: &'a BTreeMap<PreparedMediaKey, PreparedMedia>,
    theme: &'a TemplateTheme,
    inline_text_nodes: BTreeSet<StableId>,
}

pub(crate) struct SlideChrome<'a> {
    pub page_size: EmuSize,
    pub repeated_heading: Option<&'a wasmppt_deck::PlannedFragment>,
}

pub(crate) fn compose_slide(
    page: &PhysicalPage,
    chrome: SlideChrome<'_>,
    layout: &TemplateLayout,
    theme: &TemplateTheme,
    regions: &BTreeMap<StableId, &TemplateRegion>,
    nodes: &BTreeMap<StableId, &SemanticNode>,
    media: &BTreeMap<PreparedMediaKey, PreparedMedia>,
) -> Result<ComposedSlide, ComposeError> {
    let SlideChrome {
        page_size,
        repeated_heading,
    } = chrome;
    let visibility = if page.hidden { " show=\"0\"" } else { "" };
    let mut writer = SlideWriter {
        xml: format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><p:sld xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:r=\"{OFFICE_REL}\" xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\"{visibility}><p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/><a:chOff x=\"0\" y=\"0\"/><a:chExt cx=\"0\" cy=\"0\"/></a:xfrm></p:grpSpPr>"
        ),
        relationships: format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"{OFFICE_REL}/slideLayout\" Target=\"../{}\"/>",
            xml_attr(
                layout
                    .source_part
                    .strip_prefix("ppt/")
                    .unwrap_or(&layout.source_part)
            )
        ),
        next_shape_id: 2,
        next_relationship_id: 2,
        parts: Vec::new(),
        table_header_rules: Vec::new(),
        nodes,
        media,
        theme,
        inline_text_nodes: inline_text_node_ids(nodes),
    };

    if page.continuation.ordinal > 1 {
        if let Some(node_id) = page.continuation.repeated_heading_node_id {
            if let Some(node) = nodes.get(&node_id) {
                if let SemanticContent::Text(text) = &node.content {
                    let continuation_region = layout.region_ids.iter().find_map(|id| {
                        regions
                            .get(id)
                            .copied()
                            .filter(|region| region.role == RegionRole::Title)
                    });
                    let frame = continuation_region.map_or_else(
                        || EmuRect {
                            x: page_size.width / 20,
                            y: page_size.height / 25,
                            width: page_size.width / 10 * 9,
                            height: page_size.height / 8,
                        },
                        |region| region.frame,
                    );
                    let frame = repeated_heading.map_or(frame, |fragment| fragment.frame);
                    writer.text_shape(
                        frame,
                        "Continuation heading",
                        &[Paragraph::rich(
                            page.continuation.heading_text(text).runs,
                            0,
                        )],
                        continuation_region,
                        Some(
                            repeated_heading
                                .map_or(2_400, |fragment| fragment.type_choice.font_size),
                        ),
                    )?;
                }
            }
        }
    }

    for planned_shape in planned_shapes_for_inline_nodes(page, &writer.inline_text_nodes) {
        let region = regions
            .get(&planned_shape.template_region_id)
            .copied()
            .ok_or_else(|| {
                ComposeError::new(
                    ComposeErrorCode::InvalidContract,
                    format!(
                        "planned region references missing template region {}",
                        planned_shape.template_region_id
                    ),
                )
            })?;
        if planned_shape.compact_inline {
            writer.inline_text_shape(&planned_shape.fragments, region)?;
        } else if let Some(fragment) = planned_shape.fragments.first() {
            if region.role == RegionRole::Title && page.continuation.label.is_some() {
                if let Some(SemanticNode {
                    content: SemanticContent::Text(text),
                    ..
                }) = nodes.get(&fragment.source_node_id).copied()
                {
                    writer.text_shape(
                        fragment.frame,
                        "Title",
                        &[Paragraph::rich(
                            page.continuation.heading_text(text).runs,
                            0,
                        )],
                        Some(region),
                        Some(fragment.type_choice.font_size),
                    )?;
                } else {
                    writer.fragment(fragment, region)?;
                }
            } else {
                writer.fragment(fragment, region)?;
            }
        }
    }
    // Append decorations after source-owned shapes to preserve their stable shape IDs.
    writer.write_table_header_rules()?;
    writer
        .xml
        .push_str("</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sld>");
    writer.relationships.push_str("</Relationships>");
    Ok(ComposedSlide {
        xml: writer.xml.into_bytes(),
        relationships: writer.relationships.into_bytes(),
        parts: writer.parts,
    })
}

fn matching_region_run_end(regions: &[PlannedRegion], start: usize) -> usize {
    let Some(first) = regions.get(start) else {
        return start;
    };
    let mut end = start + 1;
    while regions.get(end).is_some_and(|next| {
        next.template_region_id == first.template_region_id && next.placement == first.placement
    }) {
        end += 1;
    }
    end
}

/// One PresentationML shape emitted from a physical page plan.
#[derive(Clone, Debug)]
pub struct PlannedShape<'a> {
    pub template_region_id: StableId,
    pub fragments: Vec<&'a PlannedFragment>,
    pub frame: EmuRect,
    pub compact_inline: bool,
}

/// Returns the exact shape groups used by the PresentationML composer.
///
/// Consumers that project composed slides into another representation use this
/// inventory to preserve shape identifiers and geometry after inline text
/// fragments are coalesced.
pub fn planned_shapes<'a>(page: &'a PhysicalPage, spec: &DeckSpec) -> Vec<PlannedShape<'a>> {
    let mut inline_text_nodes = BTreeSet::new();
    for slide in &spec.logical_slides {
        collect_inline_text_node_ids(&slide.nodes, &mut inline_text_nodes);
    }
    planned_shapes_for_inline_nodes(page, &inline_text_nodes)
}

fn collect_inline_text_node_ids(nodes: &[SemanticNode], output: &mut BTreeSet<StableId>) {
    for node in nodes {
        if let Some(children) = inline_formula_children(node) {
            output.extend(
                children
                    .iter()
                    .filter(|child| matches!(child.content, SemanticContent::Text(_)))
                    .map(|child| child.id),
            );
        }
        if let SemanticContent::Children(children) = &node.content {
            collect_inline_text_node_ids(children, output);
        }
    }
}

fn planned_shapes_for_inline_nodes<'a>(
    page: &'a PhysicalPage,
    inline_text_nodes: &BTreeSet<StableId>,
) -> Vec<PlannedShape<'a>> {
    let mut output = Vec::new();
    let mut region_index = 0usize;
    while region_index < page.regions.len() {
        let first_region = &page.regions[region_index];
        let region_end = matching_region_run_end(&page.regions, region_index);
        let fragments = page.regions[region_index..region_end]
            .iter()
            .flat_map(|planned| planned.fragments.iter())
            .collect::<Vec<_>>();
        let mut fragment_index = 0usize;
        while fragment_index < fragments.len() {
            let first = fragments[fragment_index];
            let compact_inline = inline_text_nodes.contains(&first.source_node_id);
            let mut end = fragment_index + 1;
            if compact_inline {
                while let Some(next) = fragments.get(end) {
                    let previous = fragments[end - 1];
                    if !inline_text_nodes.contains(&next.source_node_id)
                        || previous.frame.y != next.frame.y
                        || previous.frame.height != next.frame.height
                        || previous.frame.x.saturating_add(previous.frame.width) != next.frame.x
                        || previous.type_choice != next.type_choice
                    {
                        break;
                    }
                    end += 1;
                }
            }
            let grouped = fragments[fragment_index..end].to_vec();
            let last = grouped.last().copied().unwrap_or(first);
            output.push(PlannedShape {
                template_region_id: first_region.template_region_id,
                fragments: grouped,
                frame: EmuRect {
                    width: last
                        .frame
                        .x
                        .saturating_add(last.frame.width)
                        .saturating_sub(first.frame.x),
                    ..first.frame
                },
                compact_inline,
            });
            fragment_index = end;
        }
        region_index = region_end;
    }
    output
}

impl SlideWriter<'_> {
    fn inline_text_shape(
        &mut self,
        fragments: &[&PlannedFragment],
        region: &TemplateRegion,
    ) -> Result<(), ComposeError> {
        let first = fragments.first().ok_or_else(|| {
            ComposeError::new(
                ComposeErrorCode::InvalidContract,
                "inline text shape has no fragments",
            )
        })?;
        let last = fragments.last().unwrap_or(first);
        let mut runs = Vec::new();
        for fragment in fragments {
            let node = self
                .nodes
                .get(&fragment.source_node_id)
                .copied()
                .ok_or_else(|| {
                    ComposeError::new(
                        ComposeErrorCode::InvalidContract,
                        format!(
                            "fragment references missing node {}",
                            fragment.source_node_id
                        ),
                    )
                })?;
            let SemanticContent::Text(text) = &node.content else {
                return Err(ComposeError::new(
                    ComposeErrorCode::InvalidContract,
                    "inline text fragment is not text",
                ));
            };
            runs.extend(slice_rich_text(text, fragment.slice)?);
        }
        self.text_shape_mode(
            EmuRect {
                width: last
                    .frame
                    .x
                    .saturating_add(last.frame.width)
                    .saturating_sub(first.frame.x),
                ..first.frame
            },
            "Content",
            &[Paragraph::rich(runs, 0)],
            Some(region),
            Some(first.type_choice.font_size),
            true,
        )
    }

    fn fragment(
        &mut self,
        fragment: &PlannedFragment,
        region: &TemplateRegion,
    ) -> Result<(), ComposeError> {
        let node = self
            .nodes
            .get(&fragment.source_node_id)
            .copied()
            .ok_or_else(|| {
                ComposeError::new(
                    ComposeErrorCode::InvalidContract,
                    format!(
                        "fragment references missing node {}",
                        fragment.source_node_id
                    ),
                )
            })?;
        match &node.content {
            SemanticContent::Text(text) => {
                let runs = slice_rich_text(text, fragment.slice)?;
                let compact = self.inline_text_nodes.contains(&node.id);
                self.text_shape_mode(
                    fragment.frame,
                    role_name(node),
                    &[Paragraph::rich(runs, 0)],
                    Some(region),
                    Some(fragment.type_choice.font_size),
                    compact,
                )
            }
            SemanticContent::Code(code) => {
                let lines = slice_code(&code.code, fragment.slice)?;
                let paragraphs = lines
                    .into_iter()
                    .map(|line| Paragraph {
                        runs: vec![RichTextRun {
                            math: None,
                            text: line,
                            marks: wasmppt_deck::TextMarks {
                                inline_code: true,
                                ..Default::default()
                            },
                            hyperlink: None,
                        }],
                        level: 0,
                        bullet: Bullet::None,
                        list: false,
                        item_end: false,
                        alignment: None,
                    })
                    .collect::<Vec<_>>();
                self.text_shape(
                    fragment.frame,
                    role_name(node),
                    &paragraphs,
                    Some(region),
                    Some(fragment.type_choice.font_size),
                )
            }
            SemanticContent::List(list) => {
                let paragraphs = list_paragraphs(list, fragment.slice)?;
                self.text_shape(
                    fragment.frame,
                    role_name(node),
                    &paragraphs,
                    Some(region),
                    Some(fragment.type_choice.font_size),
                )
            }
            SemanticContent::Image(image) => {
                let media = self
                    .media
                    .get(&PreparedMediaKey::Resource(image.resource_id))
                    .ok_or_else(|| {
                        ComposeError::new(
                            ComposeErrorCode::InvalidContract,
                            "prepared image is missing",
                        )
                    })?;
                let placement = fragment.media.ok_or_else(|| {
                    ComposeError::new(
                        ComposeErrorCode::InvalidContract,
                        "planned image placement is missing",
                    )
                })?;
                self.picture(&image.alt_text, media, placement, None)
            }
            SemanticContent::Svg(svg) => {
                let formula_key = PreparedMediaKey::Formula(node.id);
                let key = if self.media.contains_key(&formula_key) {
                    formula_key
                } else {
                    PreparedMediaKey::Resource(svg.resource_id)
                };
                let media = self.media.get(&key).ok_or_else(|| {
                    ComposeError::new(ComposeErrorCode::InvalidContract, "prepared SVG is missing")
                })?;
                let fallback_key = if matches!(key, PreparedMediaKey::Formula(_)) {
                    PreparedMediaKey::FormulaFallback(node.id)
                } else {
                    PreparedMediaKey::Resource(svg.fallback_resource_id.ok_or_else(|| {
                        ComposeError::new(
                            ComposeErrorCode::InvalidContract,
                            "SVG has no PNG fallback resource",
                        )
                    })?)
                };
                let fallback = self.media.get(&fallback_key).ok_or_else(|| {
                    ComposeError::new(
                        ComposeErrorCode::InvalidContract,
                        "prepared SVG fallback is missing",
                    )
                })?;
                let placement = fragment.media.ok_or_else(|| {
                    ComposeError::new(
                        ComposeErrorCode::InvalidContract,
                        "planned SVG placement is missing",
                    )
                })?;
                self.picture(
                    svg.source_text.as_deref().unwrap_or("Vector graphic"),
                    media,
                    placement,
                    Some(fallback),
                )
            }
            SemanticContent::Children(_) => Err(ComposeError::new(
                ComposeErrorCode::InvalidContract,
                "container nodes do not own composed shapes",
            )),
            SemanticContent::Table(table) => self.table(fragment, table, region),
            SemanticContent::Chart(chart) => self.chart(fragment, chart),
        }
    }

    fn table(
        &mut self,
        fragment: &PlannedFragment,
        table: &TableContent,
        region: &TemplateRegion,
    ) -> Result<(), ComposeError> {
        let (start, end) = match fragment.slice {
            FragmentSlice::Whole => (0, table.rows.len()),
            FragmentSlice::TableRows { start, end } => (start as usize, end as usize),
            _ => {
                return Err(ComposeError::new(
                    ComposeErrorCode::InvalidContract,
                    "table fragment has a non-table slice",
                ));
            }
        };
        let selected = table
            .rows
            .get(start..end)
            .filter(|rows| !rows.is_empty())
            .ok_or_else(|| {
                ComposeError::new(
                    ComposeErrorCode::InvalidContract,
                    "table slice is empty or outside its source",
                )
            })?;
        let repeated = usize::try_from(fragment.repeat_table_header_rows).map_err(|_| {
            ComposeError::new(ComposeErrorCode::WorkLimit, "table header count overflow")
        })?;
        let header_count = usize::try_from(table.header_rows)
            .map_err(|_| {
                ComposeError::new(ComposeErrorCode::WorkLimit, "table header count overflow")
            })?
            .min(table.rows.len());
        if repeated > header_count || (start == 0 && repeated != 0) {
            return Err(ComposeError::new(
                ComposeErrorCode::InvalidContract,
                "planned repeated table headers do not match the source table",
            ));
        }
        let rows = table.rows[..repeated]
            .iter()
            .chain(selected.iter())
            .collect::<Vec<_>>();
        let column_count = table.columns.len();
        if column_count == 0 || rows.iter().any(|row| row.cells.len() != column_count) {
            return Err(ComposeError::new(
                ComposeErrorCode::InvalidContract,
                "table rows must match the declared non-empty column set",
            ));
        }

        let shape_id = self.take_shape_id()?;
        let frame = fragment.frame;
        self.xml.push_str(&format!(
            "<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id=\"{shape_id}\" name=\"Table {shape_id}\"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></p:xfrm><a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/table\"><a:tbl><a:tblPr firstRow=\"{}\" bandRow=\"1\"/><a:tblGrid>",
            frame.x,
            frame.y,
            frame.width,
            frame.height,
            u8::from(header_count > 0)
        ));
        let column_widths =
            wasmppt_deck::table_column_widths(table, frame.width).ok_or_else(|| {
                ComposeError::new(
                    ComposeErrorCode::InvalidContract,
                    "table column frame is too narrow",
                )
            })?;
        for width in &column_widths {
            self.xml.push_str(&format!("<a:gridCol w=\"{width}\"/>"));
        }
        self.xml.push_str("</a:tblGrid>");
        let row_heights = if fragment.table_row_heights.is_empty() {
            table_row_lengths(&rows, &column_widths, frame.height)?
        } else {
            fragment.table_row_heights.clone()
        };
        let surface = grayscale_rgb(theme_rgb(self.theme, "lt1", 0x00ff_ffff));
        let text = grayscale_rgb(theme_rgb(self.theme, "dk1", 0x0017_2033));
        let alternate_surface = mix_rgb(text, surface, 2);
        let header_fill = surface;
        let visible_headers = if start == 0 {
            header_count.min(selected.len())
        } else {
            repeated
        };
        let mut rule_positions = vec![frame.y + frame.height];
        if visible_headers > 0 && visible_headers < rows.len() {
            rule_positions.push(frame.y + row_heights.iter().take(visible_headers).sum::<i64>());
        }
        for y in rule_positions {
            for segment in table_rule_segments(frame, &column_widths, y) {
                self.table_header_rules.push((segment, 0x000000));
            }
        }

        let mut body_style = region.text_levels.first().cloned().unwrap_or_default();
        body_style.color = Some(TemplateTextColor {
            scheme: None,
            rgb: text,
        });
        body_style.bold = Some(false);
        body_style.margin_left = Some(0);
        body_style.indent = Some(0);
        for (rendered_index, (row, height)) in rows.iter().zip(row_heights).enumerate() {
            let source_index = if rendered_index < repeated {
                rendered_index
            } else {
                start + rendered_index - repeated
            };
            let header = source_index < header_count;
            self.xml.push_str(&format!("<a:tr h=\"{height}\">"));
            for (column_index, cell) in row.cells.iter().enumerate() {
                self.xml.push_str("<a:tc><a:txBody><a:bodyPr/><a:lstStyle>");
                self.xml.push_str("</a:lstStyle>");
                let paragraph = Paragraph::rich(cell.content.runs.clone(), 0)
                    .aligned(table.columns[column_index].alignment);
                self.paragraph(
                    &paragraph,
                    Some(&body_style),
                    None,
                    Some(wasmppt_deck::table_row_font_size(
                        fragment.type_choice.font_size,
                        header,
                    )),
                    false,
                )?;
                self.xml.push_str("</a:txBody><a:tcPr anchor=\"ctr\" marL=\"114300\" marR=\"114300\" marT=\"63500\" marB=\"63500\">");
                let fill = if header {
                    header_fill
                } else if rendered_index % 2 == 1 {
                    alternate_surface
                } else {
                    surface
                };
                // CT_TableCellProperties requires border lines before its fill choice.
                for side in ["L", "R", "T", "B"] {
                    self.xml
                        .push_str(&format!("<a:ln{side}><a:noFill/></a:ln{side}>"));
                }
                self.xml.push_str(&format!(
                    "<a:solidFill><a:srgbClr val=\"{fill:06X}\"/></a:solidFill>"
                ));
                self.xml.push_str("</a:tcPr></a:tc>");
            }
            self.xml.push_str("</a:tr>");
        }
        self.xml
            .push_str("</a:tbl></a:graphicData></a:graphic></p:graphicFrame>");
        Ok(())
    }

    fn write_table_header_rules(&mut self) -> Result<(), ComposeError> {
        for (frame, color) in std::mem::take(&mut self.table_header_rules) {
            let shape_id = self.take_shape_id()?;
            self.xml.push_str(&format!(
                "<p:sp><p:nvSpPr><p:cNvPr id=\"{shape_id}\" name=\"Table header separator {shape_id}\"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"0\"/></a:xfrm><a:prstGeom prst=\"line\"><a:avLst/></a:prstGeom><a:noFill/><a:ln w=\"6350\" cap=\"flat\"><a:solidFill><a:srgbClr val=\"{color:06X}\"/></a:solidFill><a:prstDash val=\"solid\"/></a:ln></p:spPr></p:sp>",
                frame.x, frame.y, frame.width,
            ));
        }
        Ok(())
    }

    fn chart(
        &mut self,
        fragment: &PlannedFragment,
        chart: &ChartContent,
    ) -> Result<(), ComposeError> {
        if fragment.slice != FragmentSlice::Whole {
            return Err(ComposeError::new(
                ComposeErrorCode::InvalidContract,
                "charts are atomic and require a whole fragment",
            ));
        }
        let data = ChartData {
            categories: chart.categories.clone(),
            series: chart
                .series
                .iter()
                .map(|series| ChartSeriesData {
                    name: series.name.clone(),
                    values: series.values.clone(),
                })
                .collect(),
        };
        let parts = build_editable_chart(chart_kind(chart.kind), &data).map_err(|error| {
            ComposeError::new(ComposeErrorCode::InvalidContract, error.to_string())
        })?;
        let token = crate::stable_id_hex(fragment.id);
        let chart_part = format!("ppt/charts/deck-{token}.xml");
        let workbook_part = format!("ppt/embeddings/deck-{token}.xlsx");
        let chart_relationship_part = format!("ppt/charts/_rels/deck-{token}.xml.rels");
        let relationship_id = self.take_relationship_id()?;
        self.relationships.push_str(&format!(
            "<Relationship Id=\"{}\" Type=\"{OFFICE_REL}/chart\" Target=\"../charts/deck-{token}.xml\"/>",
            xml_attr(&relationship_id)
        ));
        self.parts.push(ComposedPart {
            name: chart_part,
            content_type: Some("application/vnd.openxmlformats-officedocument.drawingml.chart+xml"),
            bytes: parts.chart_xml,
        });
        self.parts.push(ComposedPart {
            name: workbook_part,
            content_type: Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
            bytes: parts.workbook,
        });
        self.parts.push(ComposedPart {
            name: chart_relationship_part,
            content_type: None,
            bytes: format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"{OFFICE_REL}/package\" Target=\"../embeddings/deck-{token}.xlsx\"/></Relationships>"
            )
            .into_bytes(),
        });
        let shape_id = self.take_shape_id()?;
        let frame = fragment.frame;
        self.xml.push_str(&format!(
            "<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id=\"{shape_id}\" name=\"Chart {shape_id}\"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></p:xfrm><a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/chart\"><c:chart xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\" r:id=\"{}\"/></a:graphicData></a:graphic></p:graphicFrame>",
            frame.x,
            frame.y,
            frame.width,
            frame.height,
            xml_attr(&relationship_id)
        ));
        Ok(())
    }

    fn text_shape(
        &mut self,
        frame: EmuRect,
        name: &str,
        paragraphs: &[Paragraph],
        region: Option<&TemplateRegion>,
        requested_font_size: Option<u32>,
    ) -> Result<(), ComposeError> {
        self.text_shape_mode(frame, name, paragraphs, region, requested_font_size, false)
    }

    fn text_shape_mode(
        &mut self,
        frame: EmuRect,
        name: &str,
        paragraphs: &[Paragraph],
        region: Option<&TemplateRegion>,
        requested_font_size: Option<u32>,
        compact: bool,
    ) -> Result<(), ComposeError> {
        let shape_id = self.take_shape_id()?;
        let style = region.and_then(|region| region.text_levels.first());
        let body_margins = if compact {
            " lIns=\"0\" tIns=\"0\" rIns=\"0\" bIns=\"0\"".to_owned()
        } else {
            margins(region)
        };
        self.xml.push_str(&format!(
            "<p:sp><p:nvSpPr><p:cNvPr id=\"{shape_id}\" name=\"{}\"/><p:cNvSpPr txBox=\"1\"/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom><a:noFill/><a:ln><a:noFill/></a:ln></p:spPr><p:txBody><a:bodyPr{} wrap=\"square\"><a:noAutofit/></a:bodyPr><a:lstStyle>",
            xml_attr(name), frame.x, frame.y, frame.width, frame.height,
            body_margins
        ));
        self.xml.push_str("</a:lstStyle>");
        for paragraph in paragraphs {
            self.paragraph(paragraph, style, region, requested_font_size, compact)?;
        }
        self.xml.push_str("</p:txBody></p:sp>");
        Ok(())
    }

    fn paragraph(
        &mut self,
        paragraph: &Paragraph,
        style: Option<&TemplateTextLevel>,
        region: Option<&TemplateRegion>,
        requested: Option<u32>,
        compact: bool,
    ) -> Result<(), ComposeError> {
        let level = paragraph.level.min(8);
        let (margin, indent) = if paragraph.list && !compact {
            region
                .map(|region| {
                    wasmppt_deck::list_paragraph_indentation(
                        region,
                        level,
                        !matches!(paragraph.bullet, Bullet::None),
                    )
                })
                .unwrap_or_else(|| wasmppt_deck::paragraph_indentation(style, level, compact))
        } else {
            wasmppt_deck::paragraph_indentation(style, level, compact)
        };
        let alignment = paragraph.alignment.map_or("", |alignment| match alignment {
            TableColumnAlignment::Start => " algn=\"l\"",
            TableColumnAlignment::Center => " algn=\"ctr\"",
            TableColumnAlignment::End => " algn=\"r\"",
        });
        self.xml.push_str(&format!(
            "<a:p><a:pPr lvl=\"{level}\" marL=\"{margin}\" indent=\"{indent}\"{alignment}>"
        ));
        if let Some(spacing) = style.and_then(|style| style.line_spacing_percent) {
            self.xml
                .push_str(&format!("<a:lnSpc><a:spcPct val=\"{spacing}\"/></a:lnSpc>"));
        }
        if paragraph.list && paragraph.item_end {
            if let Some(region) = region {
                let spacing = wasmppt_deck::list_item_space_after(region, level);
                if spacing > 0 {
                    self.xml.push_str(&format!(
                        "<a:spcAft><a:spcPts val=\"{spacing}\"/></a:spcAft>"
                    ));
                }
            }
        }
        match paragraph.bullet {
            Bullet::None => self.xml.push_str("<a:buNone/>"),
            Bullet::Unordered => self.xml.push_str("<a:buChar char=\"•\"/>"),
            Bullet::Ordered(start) => self.xml.push_str(&format!(
                "<a:buAutoNum type=\"arabicPeriod\" startAt=\"{}\"/>",
                start.max(1)
            )),
        }
        self.xml.push_str("</a:pPr>");
        for run in &paragraph.runs {
            let hyperlink = run
                .hyperlink
                .as_ref()
                .map(|link| self.hyperlink(link))
                .transpose()?
                .flatten();
            let font_size = requested
                .filter(|size| *size > 0)
                .or_else(|| style.and_then(|style| style.font_size))
                .unwrap_or(1_800);
            let color = style
                .and_then(|s| s.color.as_ref())
                .map_or_else(|| theme_rgb(self.theme, "dk1", 0), |c| c.rgb & 0x00ff_ffff);
            let equation = run
                .math
                .as_ref()
                .and_then(|m| m.mathml.as_deref())
                .and_then(|m| crate::math::equation(m, font_size, color));
            if let Some(native) = &equation {
                self.xml.push_str(&format!(r#"<mc:AlternateContent xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" xmlns:a14="http://schemas.microsoft.com/office/drawing/2010/main" xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math"><mc:Choice Requires="a14"><a14:m><m:oMath>{native}</m:oMath></a14:m></mc:Choice><mc:Fallback>"#));
            }
            self.xml.push_str(r#"<a:r><a:rPr lang="en-US""#);
            self.xml.push_str(&format!(" sz=\"{font_size}\""));
            if run.marks.bold || style.and_then(|style| style.bold).unwrap_or(false) {
                self.xml.push_str(" b=\"1\"");
            }
            if run.marks.italic || style.and_then(|style| style.italic).unwrap_or(false) {
                self.xml.push_str(" i=\"1\"");
            }
            if run.marks.strikethrough {
                self.xml.push_str(" strike=\"sngStrike\"");
            }
            self.xml.push('>');
            if let Some(color) = style.and_then(|style| style.color.as_ref()) {
                if let Some(scheme) = &color.scheme {
                    self.xml.push_str(&format!(
                        "<a:solidFill><a:schemeClr val=\"{}\"/></a:solidFill>",
                        xml_attr(scheme)
                    ));
                } else {
                    self.xml.push_str(&format!(
                        "<a:solidFill><a:srgbClr val=\"{:06X}\"/></a:solidFill>",
                        color.rgb & 0x00ff_ffff
                    ));
                }
            }
            let typeface = if run.marks.inline_code {
                Some(wasmppt_deck::CODE_TYPEFACE)
            } else {
                style.and_then(|style| style.latin_typeface.as_deref())
            };
            if let Some(typeface) = typeface {
                self.xml
                    .push_str(&format!("<a:latin typeface=\"{}\"/>", xml_attr(typeface)));
            }
            if let Some(id) = hyperlink {
                self.xml
                    .push_str(&format!("<a:hlinkClick r:id=\"{}\"/>", xml_attr(&id)));
            }
            if let Some(math) = &run.math {
                let id = self.take_relationship_id()?;
                let media = self
                    .media
                    .get(&PreparedMediaKey::Inline(math.resource_id, color))
                    .ok_or_else(|| {
                        ComposeError::new(
                            ComposeErrorCode::InvalidContract,
                            "missing inline math SVG",
                        )
                    })?;
                let target = xml_attr(
                    media
                        .part_name
                        .strip_prefix("ppt/")
                        .unwrap_or(&media.part_name),
                );
                self.relationships.push_str(&format!(
                    r#"<Relationship Id="{id}" Type="{OFFICE_REL}/image" Target="../{target}"/>"#
                ));
                self.xml.push_str(&format!(r#"<a:extLst><a:ext uri="{{D50E383B-5783-4802-87CB-77910D63CA7A}}"><w:formula xmlns:w="urn:wasmppt:inline-math:1" r:embed="{id}" width="{}" height="{}"/></a:ext></a:extLst>"#,math.width,math.height));
            }
            self.xml.push_str(
                if !compact
                    && (run.text.starts_with(char::is_whitespace)
                        || run.text.ends_with(char::is_whitespace))
                {
                    "</a:rPr><a:t xml:space=\"preserve\">"
                } else {
                    "</a:rPr><a:t>"
                },
            );
            self.xml.push_str(&xml_text(&run.text));
            self.xml.push_str("</a:t></a:r>");
            if equation.is_some() {
                self.xml.push_str("</mc:Fallback></mc:AlternateContent>");
            }
        }
        self.xml.push_str("<a:endParaRPr/></a:p>");
        Ok(())
    }

    fn hyperlink(
        &mut self,
        link: &wasmppt_deck::SafeHyperlink,
    ) -> Result<Option<String>, ComposeError> {
        let target = match link.kind {
            HyperlinkKind::Web => link.target.clone(),
            HyperlinkKind::Email | HyperlinkKind::Telephone => link.target.clone(),
            HyperlinkKind::SourceAnchor => return Ok(None),
        };
        let id = self.take_relationship_id()?;
        self.relationships.push_str(&format!(
            "<Relationship Id=\"{}\" Type=\"{OFFICE_REL}/hyperlink\" Target=\"{}\" TargetMode=\"External\"/>",
            xml_attr(&id), xml_attr(&target)
        ));
        Ok(Some(id))
    }

    fn picture(
        &mut self,
        alt: &str,
        media: &PreparedMedia,
        placement: wasmppt_deck::MediaPlacement,
        svg_fallback: Option<&PreparedMedia>,
    ) -> Result<(), ComposeError> {
        if media.size != Some(placement.source_size) || !placement.is_canonical() {
            return Err(ComposeError::new(
                ComposeErrorCode::InvalidContract,
                "prepared media dimensions differ from the resolved plan",
            ));
        }
        let shape_id = self.take_shape_id()?;
        let fallback_relationship_id = self.take_relationship_id()?;
        let fallback_media = svg_fallback.unwrap_or(media);
        let fallback_target = fallback_media
            .part_name
            .strip_prefix("ppt/")
            .unwrap_or(&fallback_media.part_name);
        self.relationships.push_str(&format!(
            "<Relationship Id=\"{}\" Type=\"{OFFICE_REL}/image\" Target=\"../{}\"/>",
            xml_attr(&fallback_relationship_id),
            xml_attr(fallback_target)
        ));
        let crop = crop_xml(placement.crop);
        let visible_frame = placement.visible_frame;
        let svg_extension = if svg_fallback.is_some() {
            let svg_relationship_id = self.take_relationship_id()?;
            let svg_target = media
                .part_name
                .strip_prefix("ppt/")
                .unwrap_or(&media.part_name);
            self.relationships.push_str(&format!(
                "<Relationship Id=\"{}\" Type=\"{OFFICE_REL}/image\" Target=\"../{}\"/>",
                xml_attr(&svg_relationship_id),
                xml_attr(svg_target)
            ));
            format!(
                "<a:extLst><a:ext uri=\"{{96DAC541-7B7A-43D3-8B79-37D633B846F1}}\"><asvg:svgBlip xmlns:asvg=\"http://schemas.microsoft.com/office/drawing/2016/SVG/main\" r:embed=\"{}\"/></a:ext></a:extLst>",
                xml_attr(&svg_relationship_id)
            )
        } else {
            String::new()
        };
        self.xml.push_str(&format!(
            "<p:pic><p:nvPicPr><p:cNvPr id=\"{shape_id}\" name=\"Media {shape_id}\" descr=\"{}\"/><p:cNvPicPr><a:picLocks noChangeAspect=\"1\"/></p:cNvPicPr><p:nvPr/></p:nvPicPr><p:blipFill><a:blip r:embed=\"{}\">{svg_extension}</a:blip>{crop}<a:stretch><a:fillRect/></a:stretch></p:blipFill><p:spPr><a:xfrm><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></p:spPr></p:pic>",
            xml_attr(alt),
            xml_attr(&fallback_relationship_id),
            visible_frame.x,
            visible_frame.y,
            visible_frame.width,
            visible_frame.height
        ));
        Ok(())
    }

    fn take_shape_id(&mut self) -> Result<u32, ComposeError> {
        let id = self.next_shape_id;
        self.next_shape_id = self.next_shape_id.checked_add(1).ok_or_else(|| {
            ComposeError::new(ComposeErrorCode::WorkLimit, "shape identifier overflow")
        })?;
        Ok(id)
    }

    fn take_relationship_id(&mut self) -> Result<String, ComposeError> {
        let id = self.next_relationship_id;
        self.next_relationship_id = self.next_relationship_id.checked_add(1).ok_or_else(|| {
            ComposeError::new(
                ComposeErrorCode::WorkLimit,
                "relationship identifier overflow",
            )
        })?;
        Ok(format!("rId{id}"))
    }
}

fn inline_text_node_ids(nodes: &BTreeMap<StableId, &SemanticNode>) -> BTreeSet<StableId> {
    nodes
        .values()
        .filter_map(|node| inline_formula_children(node))
        .flat_map(|children| children.iter())
        .filter(|child| matches!(child.content, SemanticContent::Text(_)))
        .map(|child| child.id)
        .collect()
}

pub(crate) fn formula_svg_node_ids(
    nodes: &BTreeMap<StableId, &SemanticNode>,
) -> BTreeSet<StableId> {
    let mut output = nodes
        .values()
        .filter(|node| node.role == wasmppt_deck::SemanticRole::DisplayMath)
        .filter(|node| matches!(node.content, SemanticContent::Svg(_)))
        .map(|node| node.id)
        .collect::<BTreeSet<_>>();
    for children in nodes
        .values()
        .filter_map(|node| inline_formula_children(node))
    {
        output.extend(
            children
                .iter()
                .filter(|child| matches!(child.content, SemanticContent::Svg(_)))
                .map(|child| child.id),
        );
    }
    output
}

fn inline_formula_children(node: &SemanticNode) -> Option<&[SemanticNode]> {
    let SemanticContent::Children(children) = &node.content else {
        return None;
    };
    (matches!(
        node.role,
        wasmppt_deck::SemanticRole::Prose | wasmppt_deck::SemanticRole::Subtitle
    ) && children
        .iter()
        .any(|child| matches!(child.content, SemanticContent::Svg(_)))
        && children
            .iter()
            .any(|child| matches!(child.content, SemanticContent::Text(_)))
        && children.iter().all(|child| {
            child.role == node.role
                && matches!(
                    child.content,
                    SemanticContent::Text(_) | SemanticContent::Svg(_)
                )
        }))
    .then_some(children)
}

#[derive(Clone)]
struct Paragraph {
    runs: Vec<RichTextRun>,
    level: u8,
    bullet: Bullet,
    list: bool,
    item_end: bool,
    alignment: Option<TableColumnAlignment>,
}

impl Paragraph {
    fn rich(runs: Vec<RichTextRun>, level: u8) -> Self {
        Self {
            runs,
            level,
            bullet: Bullet::None,
            list: false,
            item_end: false,
            alignment: None,
        }
    }
    fn aligned(mut self, alignment: TableColumnAlignment) -> Self {
        self.alignment = Some(alignment);
        self
    }
}

#[derive(Clone, Copy)]
enum Bullet {
    None,
    Unordered,
    Ordered(u32),
}

fn slice_rich_text(
    text: &RichText,
    slice: FragmentSlice,
) -> Result<Vec<RichTextRun>, ComposeError> {
    let (start, end) = match slice {
        FragmentSlice::Whole => (0, text.layout_text().len()),
        FragmentSlice::Text { start, end } => (start as usize, end as usize),
        _ => {
            return Err(ComposeError::new(
                ComposeErrorCode::InvalidContract,
                "text fragment has a non-text slice",
            ));
        }
    };
    let mut output = Vec::new();
    let mut offset = 0usize;
    for run in &text.runs {
        let run_end = offset.checked_add(run.layout_text().len()).ok_or_else(|| {
            ComposeError::new(ComposeErrorCode::WorkLimit, "rich-text byte count overflow")
        })?;
        let overlap_start = start.max(offset);
        let overlap_end = end.min(run_end);
        if overlap_start < overlap_end {
            let local_start = overlap_start - offset;
            let local_end = overlap_end - offset;
            let selected = run
                .layout_text()
                .get(local_start..local_end)
                .ok_or_else(|| {
                    ComposeError::new(
                        ComposeErrorCode::InvalidContract,
                        "text slice is not on UTF-8 boundaries",
                    )
                })?;
            let mut selected_run = run.clone();
            if run.math.is_none() {
                selected_run.text = selected.to_owned();
            }
            output.push(selected_run);
        }
        offset = run_end;
    }
    if start > end || end > offset || output.is_empty() {
        return Err(ComposeError::new(
            ComposeErrorCode::InvalidContract,
            "text slice is empty or outside its source",
        ));
    }
    Ok(output)
}

fn slice_code(code: &str, slice: FragmentSlice) -> Result<Vec<String>, ComposeError> {
    let lines = wasmppt_deck::logical_code_lines(code)
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    let (start, end) = match slice {
        FragmentSlice::Whole => (0, lines.len()),
        FragmentSlice::CodeLines { start, end } => (start as usize, end as usize),
        _ => {
            return Err(ComposeError::new(
                ComposeErrorCode::InvalidContract,
                "code fragment has a non-code slice",
            ));
        }
    };
    lines
        .get(start..end)
        .map(<[String]>::to_vec)
        .filter(|lines| !lines.is_empty())
        .ok_or_else(|| {
            ComposeError::new(
                ComposeErrorCode::InvalidContract,
                "code slice is empty or outside its source",
            )
        })
}

fn list_paragraphs(
    list: &ListContent,
    slice: FragmentSlice,
) -> Result<Vec<Paragraph>, ComposeError> {
    let (start, end) = match slice {
        FragmentSlice::Whole => (0, list.items.len()),
        FragmentSlice::ListItems { start, end } => (start as usize, end as usize),
        _ => {
            return Err(ComposeError::new(
                ComposeErrorCode::InvalidContract,
                "list fragment has a non-list slice",
            ));
        }
    };
    let items = list
        .items
        .get(start..end)
        .filter(|items| !items.is_empty())
        .ok_or_else(|| {
            ComposeError::new(
                ComposeErrorCode::InvalidContract,
                "list slice is empty or outside its source",
            )
        })?;
    let mut output = Vec::new();
    append_list(
        items,
        list.ordered,
        list.start.saturating_add(start as u32),
        0,
        &mut output,
    );
    if let Some(last) = output.last_mut() {
        last.item_end = false;
    }
    Ok(output)
}

fn append_list(
    items: &[wasmppt_deck::ListItem],
    ordered: bool,
    start: u32,
    level: u8,
    output: &mut Vec<Paragraph>,
) {
    for (index, item) in items.iter().enumerate() {
        let mut first = true;
        if item.blocks.is_empty() {
            output.push(Paragraph {
                runs: vec![],
                list: true,
                item_end: false,
                level,
                bullet: if ordered {
                    Bullet::Ordered(start.saturating_add(index as u32))
                } else {
                    Bullet::Unordered
                },
                alignment: None,
            });
        }
        for block in &item.blocks {
            let runs = match &block.content {
                SemanticContent::Text(text) => vec![text.runs.clone()],
                SemanticContent::Code(code) => wasmppt_deck::logical_code_lines(&code.code)
                    .map(|line| {
                        vec![RichTextRun {
                            math: None,
                            text: line.to_owned(),
                            marks: wasmppt_deck::TextMarks {
                                inline_code: true,
                                ..Default::default()
                            },
                            hyperlink: None,
                        }]
                    })
                    .collect(),
                _ => continue,
            };
            for runs in runs {
                output.push(Paragraph {
                    runs,
                    list: true,
                    item_end: false,
                    level,
                    bullet: if first {
                        if ordered {
                            Bullet::Ordered(start.saturating_add(index as u32))
                        } else {
                            Bullet::Unordered
                        }
                    } else {
                        Bullet::None
                    },
                    alignment: None,
                });
                first = false;
            }
        }

        if let Some(last) = output.last_mut() {
            last.item_end = true;
        }
        for child in &item.children {
            append_list(
                &child.items,
                child.ordered,
                child.start,
                level.saturating_add(1),
                output,
            );
        }
    }
}

fn crop_xml(crop: Option<wasmppt_deck::SourceCrop>) -> String {
    crop.map_or_else(
        || "<a:srcRect/>".to_owned(),
        |crop| {
            format!(
                "<a:srcRect l=\"{}\" t=\"{}\" r=\"{}\" b=\"{}\"/>",
                crop.left, crop.top, crop.right, crop.bottom
            )
        },
    )
}

fn margins(region: Option<&TemplateRegion>) -> String {
    region
        .map(|region| {
            format!(
                " lIns=\"{}\" tIns=\"{}\" rIns=\"{}\" bIns=\"{}\"",
                region.margins.left,
                region.margins.top,
                region.margins.right,
                region.margins.bottom
            )
        })
        .unwrap_or_default()
}

fn role_name(node: &SemanticNode) -> &'static str {
    match node.role {
        wasmppt_deck::SemanticRole::Title => "Title",
        wasmppt_deck::SemanticRole::Subtitle => "Subtitle",
        wasmppt_deck::SemanticRole::List => "List",
        wasmppt_deck::SemanticRole::Figure => "Figure",
        wasmppt_deck::SemanticRole::Code => "Code",
        wasmppt_deck::SemanticRole::Diagram | wasmppt_deck::SemanticRole::DisplayMath => {
            "Vector graphic"
        }
        _ => "Content",
    }
}

fn table_row_lengths(
    rows: &[&wasmppt_deck::TableRow],
    column_widths: &[i64],
    total: i64,
) -> Result<Vec<i64>, ComposeError> {
    let weights = rows
        .iter()
        .map(|row| {
            row.cells
                .iter()
                .zip(column_widths)
                .map(|(cell, width)| {
                    let capacity = u64::try_from(*width / 110_000).unwrap_or(1).max(1);
                    let characters =
                        u64::try_from(cell.content.layout_text().chars().count().max(1))
                            .unwrap_or(u64::MAX);
                    characters.div_ceil(capacity).max(1)
                })
                .max()
                .unwrap_or(1)
        })
        .collect::<Vec<_>>();
    weighted_lengths(total, &weights)
}

fn weighted_lengths(total: i64, weights: &[u64]) -> Result<Vec<i64>, ComposeError> {
    if weights.is_empty() || total <= 0 || weights.contains(&0) {
        return Err(ComposeError::new(
            ComposeErrorCode::InvalidContract,
            "table geometry must have positive dimensions and members",
        ));
    }
    let count_i64 = i64::try_from(weights.len())
        .map_err(|_| ComposeError::new(ComposeErrorCode::WorkLimit, "table size overflow"))?;
    if total < count_i64 {
        return Err(ComposeError::new(
            ComposeErrorCode::InvalidContract,
            "table frame is too small for its rows or columns",
        ));
    }
    let total_weight = weights
        .iter()
        .try_fold(0u64, |sum, weight| sum.checked_add(*weight))
        .filter(|sum| *sum > 0)
        .ok_or_else(|| ComposeError::new(ComposeErrorCode::WorkLimit, "table weight overflow"))?;
    let distributable = total.saturating_sub(count_i64);
    let mut output = Vec::with_capacity(weights.len());
    let mut assigned = 0i64;
    for (index, weight) in weights.iter().enumerate() {
        let length = if index + 1 == weights.len() {
            total.saturating_sub(assigned)
        } else {
            let weighted = u128::try_from(distributable)
                .unwrap_or_default()
                .saturating_mul(u128::from(*weight))
                / u128::from(total_weight);
            i64::try_from(weighted)
                .unwrap_or(i64::MAX)
                .saturating_add(1)
        };
        if length <= 0 {
            return Err(ComposeError::new(
                ComposeErrorCode::InvalidContract,
                "table weighted geometry collapsed a member",
            ));
        }
        assigned = assigned.saturating_add(length);
        output.push(length);
    }
    Ok(output)
}

fn theme_rgb(theme: &TemplateTheme, slot: &str, fallback: u32) -> u32 {
    theme
        .colors
        .iter()
        .find(|color| color.slot == slot)
        .map_or(fallback, |color| color.rgb & 0x00ff_ffff)
}

pub(crate) fn grayscale_rgb(rgb: u32) -> u32 {
    let gray =
        (((rgb >> 16) & 0xff) * 299 + ((rgb >> 8) & 0xff) * 587 + (rgb & 0xff) * 114 + 500) / 1_000;
    (gray << 16) | (gray << 8) | gray
}

fn mix_rgb(foreground: u32, background: u32, foreground_percent: u32) -> u32 {
    let foreground_percent = foreground_percent.min(100);
    let background_percent = 100 - foreground_percent;
    [16, 8, 0].into_iter().fold(0, |rgb, shift| {
        let foreground_channel = (foreground >> shift) & 0xff;
        let background_channel = (background >> shift) & 0xff;
        let mixed = (foreground_channel * foreground_percent
            + background_channel * background_percent
            + 50)
            / 100;
        rgb | (mixed << shift)
    })
}

const fn chart_kind(kind: ChartKind) -> EditableChartKind {
    match kind {
        ChartKind::Bar => EditableChartKind::Bar,
        ChartKind::Column => EditableChartKind::Column,
        ChartKind::Line => EditableChartKind::Line,
        ChartKind::Area => EditableChartKind::Area,
        ChartKind::Pie => EditableChartKind::Pie,
        ChartKind::Doughnut => EditableChartKind::Doughnut,
        ChartKind::Scatter => EditableChartKind::Scatter,
    }
}

fn table_rule_segments(frame: EmuRect, widths: &[i64], y: i64) -> Vec<EmuRect> {
    let mut x = frame.x;
    widths
        .iter()
        .enumerate()
        .map(|(index, width)| {
            let inset = 114_300.min(width.saturating_sub(1) / 4);
            let left = if index == 0 { 0 } else { inset };
            let right = if index + 1 == widths.len() { 0 } else { inset };
            let segment = EmuRect {
                x: x + left,
                y,
                width: width - left - right,
                height: 0,
            };
            x += width;
            segment
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_node(
        value: u8,
        role: wasmppt_deck::SemanticRole,
        content: SemanticContent,
    ) -> SemanticNode {
        SemanticNode {
            id: StableId::from_bytes([value; 16]),
            source: wasmppt_deck::SourceRange::new("formula.md", u32::from(value), 100),
            role,
            split: wasmppt_deck::SplitPolicy::Never,
            content,
        }
    }

    #[test]
    fn table_rules_reach_outer_guides_and_break_only_between_columns() {
        let frame = EmuRect {
            x: 600_000,
            y: 100_000,
            width: 3_000_000,
            height: 800_000,
        };
        let segments = table_rule_segments(frame, &[1_000_000; 3], frame.y + frame.height);
        assert_eq!(segments[0].x, frame.x);
        assert_eq!(segments[2].x + segments[2].width, frame.x + frame.width);
        for pair in segments.windows(2) {
            assert_eq!(pair[1].x - pair[0].x - pair[0].width, 228_600);
        }
        let single = table_rule_segments(frame, &[frame.width], frame.y);
        assert_eq!(single[0].x, frame.x);
        assert_eq!(single[0].width, frame.width);
    }

    #[test]
    fn code_terminal_newline_is_a_terminator_not_an_extra_paragraph() {
        assert_eq!(slice_code("a\n", FragmentSlice::Whole).unwrap(), ["a"]);
        assert_eq!(
            slice_code("a\n\n", FragmentSlice::Whole).unwrap(),
            ["a", ""]
        );
        assert_eq!(slice_code("", FragmentSlice::Whole).unwrap(), [""]);
    }

    #[test]
    fn list_code_blocks_retain_all_lines_and_monospace_marks() {
        let list = ListContent {
            ordered: false,
            start: 1,
            items: vec![wasmppt_deck::ListItem {
                id: StableId::from_bytes([3; 16]),
                source: wasmppt_deck::SourceRange::new("list.md", 0, 100),
                blocks: vec![test_node(
                    4,
                    wasmppt_deck::SemanticRole::Code,
                    SemanticContent::Code(wasmppt_deck::CodeContent {
                        language: Some("js".into()),
                        code: "a\nb\n".into(),
                    }),
                )],
                children: vec![],
            }],
        };
        let paragraphs = list_paragraphs(&list, FragmentSlice::Whole).unwrap();
        assert_eq!(paragraphs.len(), 2);
        assert_eq!(paragraphs[1].runs[0].text, "b");
        assert!(paragraphs.iter().all(|p| p.runs[0].marks.inline_code));
    }

    #[test]
    fn recognizes_inline_formula_svg_leaves() {
        let role = wasmppt_deck::SemanticRole::Prose;
        let text = test_node(
            2,
            role,
            SemanticContent::Text(RichText {
                runs: vec![RichTextRun {
                    math: None,
                    text: "Value ".to_owned(),
                    marks: Default::default(),
                    hyperlink: None,
                }],
            }),
        );
        let formula = test_node(
            3,
            role,
            SemanticContent::Svg(wasmppt_deck::SvgContent {
                resource_id: StableId::from_bytes([9; 16]),
                fallback_resource_id: None,
                source_text: Some("$V$".to_owned()),
            }),
        );
        let formula_id = formula.id;
        let parent = test_node(1, role, SemanticContent::Children(vec![text, formula]));
        let nodes = BTreeMap::from([(parent.id, &parent)]);

        assert_eq!(formula_svg_node_ids(&nodes), BTreeSet::from([formula_id]));
    }

    #[test]
    fn inline_text_shape_uses_zero_insets_and_geometry_owned_boundary_spaces() {
        let nodes = BTreeMap::new();
        let media = BTreeMap::new();
        let theme = TemplateTheme::default();
        let mut writer = SlideWriter {
            xml: String::new(),
            relationships: String::new(),
            next_shape_id: 2,
            next_relationship_id: 2,
            parts: Vec::new(),
            table_header_rules: Vec::new(),
            nodes: &nodes,
            media: &media,
            theme: &theme,
            inline_text_nodes: BTreeSet::new(),
        };
        writer
            .text_shape_mode(
                EmuRect {
                    x: 10,
                    y: 20,
                    width: 300,
                    height: 40,
                },
                "Inline text",
                &[Paragraph::rich(
                    vec![RichTextRun {
                        math: None,
                        text: " stretches them".to_owned(),
                        marks: Default::default(),
                        hyperlink: None,
                    }],
                    0,
                )],
                None,
                Some(2_000),
                true,
            )
            .unwrap();

        assert!(
            writer.xml.contains(
                "<a:bodyPr lIns=\"0\" tIns=\"0\" rIns=\"0\" bIns=\"0\" wrap=\"square\"><a:noAutofit/></a:bodyPr>"
            )
        );
        assert!(
            writer
                .xml
                .contains("<a:pPr lvl=\"0\" marL=\"0\" indent=\"0\"")
        );
        assert!(writer.xml.contains("<a:t> stretches them</a:t>"));
    }

    #[test]
    fn adjacent_inline_text_fragments_share_one_shape() {
        let role = wasmppt_deck::SemanticRole::Prose;
        let first = test_node(
            2,
            role,
            SemanticContent::Text(RichText {
                runs: vec![RichTextRun {
                    math: None,
                    text: "The ".to_owned(),
                    marks: Default::default(),
                    hyperlink: None,
                }],
            }),
        );
        let second = test_node(
            3,
            role,
            SemanticContent::Text(RichText {
                runs: vec![RichTextRun {
                    math: None,
                    text: "unit ".to_owned(),
                    marks: Default::default(),
                    hyperlink: None,
                }],
            }),
        );
        let nodes = BTreeMap::from([(first.id, &first), (second.id, &second)]);
        let media = BTreeMap::new();
        let theme = TemplateTheme::default();
        let mut writer = SlideWriter {
            xml: String::new(),
            relationships: String::new(),
            next_shape_id: 2,
            next_relationship_id: 2,
            parts: Vec::new(),
            table_header_rules: Vec::new(),
            nodes: &nodes,
            media: &media,
            theme: &theme,
            inline_text_nodes: BTreeSet::from([first.id, second.id]),
        };
        let region = TemplateRegion {
            id: StableId::from_bytes([10; 16]),
            layout_id: StableId::from_bytes([11; 16]),
            role: RegionRole::Body,
            placeholder: wasmppt_deck::PlaceholderIdentity {
                kind: "body".to_owned(),
                index: 1,
            },
            frame: EmuRect {
                x: 0,
                y: 0,
                width: 1_000,
                height: 100,
            },
            bleed_frame: None,
            generation_frame: None,
            minimum_font_size: 0,
            generation_style: Default::default(),
            list_text_levels: Vec::new(),
            margins: Default::default(),
            text_levels: vec![TemplateTextLevel::default()],
            accepts: vec![role],
            required: true,
        };
        let choice = wasmppt_deck::TypeChoice { font_size: 2_000 };
        let fragments = [
            PlannedFragment {
                table_row_heights: Vec::new(),
                id: StableId::from_bytes([20; 16]),
                source_node_id: first.id,
                slice: FragmentSlice::Whole,
                frame: EmuRect {
                    x: 100,
                    y: 200,
                    width: 300,
                    height: 400,
                },
                type_choice: choice,
                media: None,
                repeat_table_header_rows: 0,
            },
            PlannedFragment {
                table_row_heights: Vec::new(),
                id: StableId::from_bytes([21; 16]),
                source_node_id: second.id,
                slice: FragmentSlice::Whole,
                frame: EmuRect {
                    x: 400,
                    y: 200,
                    width: 350,
                    height: 400,
                },
                type_choice: choice,
                media: None,
                repeat_table_header_rows: 0,
            },
        ];

        let planned_regions = fragments
            .into_iter()
            .map(|fragment| PlannedRegion {
                template_region_id: region.id,
                placement: wasmppt_deck::RegionPlacement::Slot(0),
                frame: fragment.frame,
                fragments: vec![fragment],
            })
            .collect::<Vec<_>>();
        let page = PhysicalPage {
            id: StableId::from_bytes([30; 16]),
            logical_slide_id: StableId::from_bytes([31; 16]),
            template_layout_id: region.layout_id,
            topology: wasmppt_deck::TopologyChoice::stack(),
            hidden: false,
            continuation: wasmppt_deck::Continuation {
                ordinal: 1,
                total: 1,
                repeated_heading_node_id: None,
                label: None,
            },
            regions: planned_regions,
        };
        let shapes = planned_shapes_for_inline_nodes(&page, &BTreeSet::from([first.id, second.id]));
        assert_eq!(shapes.len(), 1);
        writer
            .inline_text_shape(&shapes[0].fragments, &region)
            .unwrap();

        assert_eq!(writer.xml.matches("<p:sp>").count(), 1);
        assert!(writer.xml.contains("<a:t>The </a:t>"));
        assert!(writer.xml.contains("<a:t>unit </a:t>"));
        assert!(writer.xml.contains("<a:ext cx=\"650\" cy=\"400\"/>"));
    }
}
