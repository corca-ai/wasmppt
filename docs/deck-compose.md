# Editable deck composition

Status: editable text, lists, raster images, SVG, deterministic GIF stills, tables, supported 2D
charts, immutable live overlays, and pull-based PPTX export implemented

`wasmppt-deck-compose` projects an exact validated `DeckSpec`, `DeckTemplatePlan`, and `DeckPlan`
tuple into PresentationML. It is a host-neutral Rust core: it neither scrapes a DOM nor invokes a
JavaScript presentation generator. A template SHA-256 mismatch, invalid plan, unsupported content,
unsafe media, or resource overrun fails with a stable `ComposeErrorCode` before an output revision
is exposed.

## Output ownership

Composition replaces the presentation's slide topology in one revision. It materializes only:

- `[Content_Types].xml`, `ppt/presentation.xml`, and its relationship part;
- generated slide and slide-relationship parts;
- media referenced by the generated slides; and
- chart parts, their relationships, and coordinated embedded XLSX workbooks.

Old slide parts and their example notes-slide parts, relationships, and content-type overrides
are removed; the shared notes master remains. Layouts, masters, themes, decorations, unrelated media, extension
markup, and unknown parts remain in the template package. `PackageOverlay` serves those untouched
parts directly from the original archive and raw-copies their compressed payloads during export.
The live overlay itself implements `PackagePartSource`, so rendering and dependency fingerprinting
operate on the same logical revision that export later serializes.

## Editable semantics

Text is emitted as DrawingML paragraphs and runs rather than flattened pictures. Bold, italic,
strikethrough, inline-code typeface, explicit template-derived font size/typeface/color, and safe
external web, mail, and telephone hyperlinks remain editable. Nested lists preserve source order,
hierarchy level, ordered start value, and deterministic indentation shared with measurement.
Code blocks inside a list preserve each logical line as editable monospace text. A terminal code
newline terminates the preceding paragraph; it does not create another paragraph. Empty code owns
one empty paragraph, consistently in validation, flow, measurement, and composition. An empty list item remains one
editable bullet or numbered paragraph, so an in-progress authoring line does not invalidate the
deck or disappear from export. Source-anchor links stay non-active until an explicit internal-slide
target contract exists.

Each shape and relationship receives a deterministic source-order identifier. Hidden state is
written on the physical slide. Multi-page logical slides append the accepted continuation label to their visible title on every
page, for example `Results (1/2)` and `Results (2/2)`. Derived pages repeat that heading as source-free
chrome. The first physical page's measured frame and type size are reused without another fit pass.
`Continuation::heading_text` adds the synthetic label while preserving the source runs and title
range. Canvas, PPTX, standalone HTML and browser PDF therefore receive the same composed title.
Template slide-number fields remain independent furniture.

Container nodes never become output shapes. The validated plan names only source-owning leaf
nodes, and each coalesced fragment becomes exactly one editable text box, list, code box, table,
picture, or chart. Composition does not re-split a planned slice or perform output-specific
column fitting.

For inline formula flow, surrounding text leaves remain editable text boxes and formula leaves
remain SVG pictures. All leaves inherit the `Prose` or `Subtitle` container role, including in a
template region that accepts only subtitles. The composer suppresses per-placeholder body margins
with explicit zero insets because the planner has already applied the parent region margins once.
An inline formula list item also emits a separate native bullet or number
paragraph at the planner's marker frame. The formula and adjacent text keep
their own planned picture and editable text shapes.
Consecutive text spans on the same planned row are rejoined into one native text box between
formula pictures so PowerPoint performs normal word spacing inside the sentence; the composer
otherwise consumes the planned horizontal frames without repeating baseline, wrapping, or
formula-size decisions. Ordinary DrawingML runs whose source starts or ends in whitespace use
`xml:space="preserve"`; the resolved run carries that intent to Canvas and HTML so code indentation
survives. Compact inline-formula text retains its source characters without that preservation
flag: the planner-owned fragment offset supplies its visible boundary gap, avoiding duplicate
word spaces when the renderer honors explicit whitespace preservation. `planned_shapes`
exposes that exact coalesced shape inventory to the Wasm
display-list projection, so browser preview, offline HTML, and PPTX use the same shape identifiers
and unioned bounds rather than comparing a merged text box with its pre-merge fragments. Formula
SVG paint that uses the CSS `currentColor` keyword resolves to the
effective template-region text color, including the slide master's color mapping, before the media
part is written. Standalone display math uses the same rule, while diagrams and other authored SVG
retain their original paint.

Tables remain native DrawingML tables. Planned row slices retain source order, continuation pages
prepend exactly the planned source header rows, and every cell uses the same editable rich-run and
hyperlink writer as ordinary text. Theme surface/text slots are converted to grayscale, with an unfilled header using regular type one point smaller than the body,
quiet alternating surfaces, and explicitly absent cell borders. Cell-owned padding (9 pt horizontally, 5 pt vertically) and a center
vertical anchor keep the declared horizontal alignment while avoiding corner-bound text. Column widths use the same source-wide content weights as planning,
with declared start/center/end alignment; a wide table keeps
extra width for its leading key column. Generated row heights come from the plan’s exact wrapped-cell measurements; composition
does not redistribute that height using character-count heuristics. Native manually authored
plans without row metadata retain the legacy proportional fallback. The weighted geometry consumes the exact planned frame, retains declared cell
alignment, and never turns a continued page into multiple independently editable tables.
Black half-point rules separate headers from body and close the bottom edge, with one segment
per column. The outer endpoints meet the table frame; only internal column boundaries
are inset to leave a small break. These editable line decorations are appended after source-owned
shapes so they cannot shift the shape IDs used by the accepted plan.

Bar, column, line, area, pie, doughnut, and scatter nodes become native chart graphic frames.
Each chart cache and its embedded `Sheet1` workbook are built by the same projection primitives
used by compiled-template chart mutation, then exposed as one immutable overlay revision. Scatter
categories are numeric X values and reject non-numeric strings. Empty inputs, series/category
length mismatches, and non-finite values fail before an overlay is returned. The closed
`DeckSpec::ChartKind` set is the editable contract; other OOXML chart families remain preserved or
diagnosed by the resolver and are never mislabeled as editable.

## Media policy

PNG and JPEG payloads pass through unchanged. Semantic planning preserves complete source images
with contain fitting, including gallery items; axes, legends, and image edges are never cropped
by candidate selection. The accepted plan already contains the allocation slot, visible shape
frame, fit mode, canonical source size, and crop metadata. The composer verifies prepared media
dimensions against that source size, then
writes the visible frame and crop verbatim; it performs no aspect-fit calculation. Alt text is
written to the picture's non-visual properties. The same planned bounds and crop survive reopened
PPTX resolution and WPDL lowering.

Plan validation rejects overlapping source-owned fragment frames, non-canonical media placement,
and font/media choices that do not match the semantic content. After the overlay is resolved, the
browser adapter also requires every
source-owned display-list element to have the exact planned bounds before it attaches source
semantics; geometry drift is a hard error rather than a missing hit-test annotation.

SVG is retained as vector media and referenced through the Office SVG extension. The base DrawingML
blip references a distinct PNG fallback while the extension references the SVG; using one SVG
relationship for both leaves unsupported Office clients with an empty picture placeholder. Formula
fallback pixels are recolored with the same effective template text color as their SVG, while
authored-diagram fallbacks retain their original paint. Reopened packages prefer the SVG extension
for browser display and fall back to the PNG only when the vector relationship is unavailable. XML
parsing rejects scripts, foreign objects, event handlers, JavaScript URLs, imports, and external references.
GIF input is decoded under byte and pixel bounds, composited onto its logical first-frame canvas,
and encoded as a deterministic PNG still in the core. These rules are identical for native and
Wasm builds.

## Streaming and bounds

`PresentationOverlay::generation_cursor()` returns an overlay cursor. Each `pull(maximum_bytes)`
accepts a positive chunk bound and emits the exact PPTX revision without constructing a complete PPTX buffer or base64 media graph. Peak
materialized memory is bounded by `ComposeLimits`; unchanged compressed source bytes and output
bytes are not retained by the composer. The revision digest covers template identity, spec
identity, the encoded plan, and every materialized logical part.

## Verification

```sh
cargo test -p wasmppt-deck-compose --all-features
cargo clippy -p wasmppt-deck-compose --all-targets --all-features -- -D warnings
cargo check -p wasmppt-deck-compose --all-features --target wasm32-unknown-unknown
```

Tests verify editable run properties and hyperlinks, nested numbering, trailing empty items,
single-table continuation slices, split-table header repetition, content-weighted table geometry,
cell alignment, theme-derived table styling, coordinated chart caches/workbooks, SVG retention,
deterministic GIF stills, unknown-part preservation, raw compressed reuse, one-byte overlay pulls,
configured bounds, and structural equality between direct live-overlay resolution and a
streamed/reopened PPTX. The Open XML SDK fixture includes editable text, a table, and a chart with
its nested workbook.

## Related documents

- [Semantic deck contracts](deck-engine.md) defines the validated input tuple.
- [Cortex Theme Starter compiler](deck-template.md) defines layout discovery and template policy.
- [Semantic layout and pagination](deck-layout.md) defines physical page and fragment planning.
- [OPC and ZIP substrate](opc.md) defines immutable overlays and exact streaming export.

Generated text boxes explicitly use `a:noAutofit`: the resolved font size and
shape bounds already encode the semantic planner's decision. No renderer-only
geometry correction is allowed. A partial plan composes ready pages solely for
preview; the Wasm generation entrypoint and public SDK refuse its export.

## Inline equations

Composition colors each equation SVG for its region. A bounded Presentation MathML reader
translates supported tokens, groups, scripts, radicals, fractions, limits and matrices to
Office Math inside an `a14:m` choice. The fallback text run carries the SVG relationship and
dimensions in an extension for preview. Missing or unsupported MathML keeps the fallback
without affecting adjacent runs. No input XML is copied into Office markup.
