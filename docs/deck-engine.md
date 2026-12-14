# Semantic deck contracts

Status: host-neutral contracts, validators, template-profile compiler, bounded planning,
editable composition, live overlays, and versioned binary codecs implemented

`wasmppt-deck` is the boundary between a host application's authoring model and the
wasmppt semantic layout and composition pipeline. It keeps Markdown, project storage,
browser APIs, and Cloudflare APIs outside the Rust core while retaining enough source
identity to return precise authoring diagnostics.

JavaScript consumers use the [semantic SDK](semantic-sdk.md), which owns this binary boundary
and separates host string keys from current source offsets. The following types describe the Rust
contracts.

## Contract flow

```text
authoring adapter -> DeckSpec + resources
template compiler -> DeckTemplatePlan
                            |
                            v
                  semantic planner -> DeckPlan
                                          |
                                          v
                              PresentationML composer
```

The contract types are independent of package I/O. An authoring adapter can validate `DeckSpec`
without running the planner, and planner tests can supply synthetic `DeckTemplatePlan` values
without opening an OPC package.

## DeckSpec

`DeckSpec` owns logical source intent. Its document-wide `layout` selects `Conference`,
`Seminar` (default), or `Handout`, independently of decorative theme. Its `ImageFit::Contain`
policy preserves full images. WDSF encodes both immediately after the document identity;
unknown purpose or fit tags fail closed. These inputs enter plan hashes and invalidate every
logical slide when changed. Generation-opted regions use the purpose typography described by
[layout](deck-layout.md); custom regions without that metadata retain authored styling.

It also owns:

- logical title and content slides, including persisted hidden state;
- stable UTF-8 byte `SourceRange` values and 128-bit `StableId` values;
- title, subtitle, prose, section, nested list, figure, caption, gallery, table,
  chart, code, diagram, display math, quote, credit, definition, and statement roles;
- bold, italic, strikethrough, inline-code, and typed safe-hyperlink rich-text runs;
- inline formula flow represented without another wire type: a `Prose` or `Subtitle` `Children`
  node containing editable text leaves and one or more SVG formula leaves in source order. Every
  leaf inherits the container role so the flow remains valid in that text region. A standalone
  `DisplayMath` remains a display formula;
- a list item with inline formula may use a `List` `Children` node containing a
  single empty native-list marker and a `Prose` inline formula flow. The two
  children share one layout group, so the editable bullet and formula remain on
  the same row;
- explicit `Never`, `Text`, `ListItems`, `TableRows`, `CodeLines`, and `Children` split policy;
- raster and SVG resources as binary bytes with media type and optional host-observed dimension
  hints, which the core validates or replaces with dimensions derived from bounded bytes. An SVG
  semantic node may name a distinct PNG fallback resource; PPTX composition requires it so Office
  clients without SVG playback still render the picture. JPEG display dimensions include bounded
  EXIF orientation rather than only its stored sample matrix;
- table columns with explicit start, center, or end alignment.
- factual image/text relations with same-paragraph, adjacent-block, or blank-separated proximity,
  source-order side, and an explicit-caption flag. These values carry authoring evidence, not
  geometry or a host-selected layout strength.

The model intentionally has no speaker-notes field. Markdown parsing, URL authorization,
project-file access and SVG production belong to the host adapter. The core validates that
the adapter's typed hyperlink target matches its safe scheme and that every referenced resource
is present. Composition deterministically decodes GIF first frames so native and Wasm hosts do
not produce different still images.

Because the semantic model has no speaker-notes field, deck composition treats notes attached
to POTX example slides as example content rather than reusable template furniture. Replacing the
example slides removes their notes-slide parts, relationships, and content-type overrides while
preserving the shared notes master and unrelated opaque template parts.

Native hosts can call `StableId::from_source` for deterministic source-derived identity, but a
changed source range changes that ID. Editors that retain identity across unrelated insertions
must preserve their own semantic identities. The SDK derives binary IDs from document and object
keys rather than source ranges. Derived physical page IDs use the logical slide ID and its one-based continuation
ordinal; fragment IDs use the complete source node ID and fragment slice.

## Template and physical plans

`DeckTemplatePlan` contains the compiled template identity and SHA-256, exact page size,
deterministic cache key, theme fonts and colors, title, statement, and content-envelope layouts,
semantic regions, and preserved assets. Each region has a safe EMU frame and may have a larger
media-only bleed frame. Generation bounds and media bleed are independent authorizations:
a media-only region may occupy either, while text stays inside the generation bounds or safe
frame. Declaring text generation bounds never masks an existing bleed area. Regions also carry
a standard placeholder type/index, resolved text margins and
hierarchy, a role, accepted semantic roles, and a required marker.
Assets retain their original package part and exact XML source range so a later composer can
copy unknown markup from the hash-matched POTX rather than reconstructing it. Visible layout
and shape names are not part of this contract.

`DeckPlan` contains physical pages grouped by logical slide. A page carries its stable ID,
selected template-layout ID, explicit topology kind and slot count, hidden state, one-based
continuation ordinal and total, repeated heading identity, optional accepted `n/total` label, and
planned regions. The label also becomes a measured synthetic suffix on the visible title of every
continued page. Templates independently own page-number fields. A planned region is either fixed
template furniture/content or assigned to one indexed
topology slot. For pictures its frame is the complete allocated slot, while the fragment frame is
the actual visible picture bounds. Each
`PlannedFragment` owns:

- one source node;
- a whole, UTF-8 text, list-item, table-row, or code-line slice;
- an exact visible frame inside its planned and template regions;
- an explicit font size for editable text content;
- for raster images and SVG, one resolved `MediaPlacement` containing the allocated slot, exact
  visible frame, contain/cover fit, canonical display-axis source size, and optional normalized
  centered source crop. The placement is the only picture geometry consumed downstream;
- repeated table-header row count for the first continued table fragment on a page.

The plan names its `DeckSpec` and `DeckTemplatePlan` identities and repeats the exact page
size. Composition MUST reject a mismatched input set rather than silently reflow it.

## Validation

`validate_deck_spec` checks unique non-nil identities, nested source containment,
role/content/split consistency, safe hyperlinks, resource ownership, table and chart
shape, finite chart values, and configured safety limits.

`validate_deck_plan` additionally checks:

- every renderable semantic source extent is covered exactly once;
- text slices are contiguous UTF-8 boundaries and list/table slices are contiguous;
- physical fragment order matches semantic source order, including source-ordered image/text
  pairs and caption associations;
- every page and fragment stays on its logical slide and an accepting template region;
- topology kinds have a legal slot count and every slotted region references an existing slot;
- template, planned-region, and fragment geometry is positive and contained;
- picture source dimensions match bounded resource-byte inspection, contain frames and cover crops
  exactly match their recorded slot/source inputs, and SVG never selects cover;
- physical page groups preserve logical-slide order;
- continuation ordinals, totals, hidden state, page IDs, and fragment IDs are stable.
- selected layouts, repeated headings, continuation labels, and repeated table headers agree
  exactly with their source and template ownership.

Failures use append-only numeric `DeckDiagnosticCode` values. The public code wrapper
retains unknown future numeric values, and `known_name` returns `None` instead of mapping
them to a misleading older meaning.

## Binary boundary and limits

The [binary codecs](../crates/wasmppt-deck/src/wire.rs) implement these little-endian envelopes:

| Magic | Version | Value |
| --- | ---: | --- |
| `WDSF` | 6 | `DeckSpec`, document layout options, SVG fallback references, source relations, and binary resources |
| `WDTP` | 6 | `DeckTemplatePlan` |
| `WDPL` | 5 | `DeckPlan` |

Vectors and strings are length-prefixed. Media remains raw bytes rather than JSON or
base64. Encoding order follows source and plan vector order, so equal values produce
equal bytes. Decoders reject unknown schema versions, invalid tags and UTF-8, truncation,
trailing bytes, and configured payload, string, collection, depth, node, resource, page,
and fragment limits before allocating the declared content.

`DeckLimitCode` values are append-only and identify each bounded dimension. Callers may
tighten `DeckLimits` for a host but MUST NOT turn a limit failure into partial content.
Checked-in hexadecimal fixtures pin WDSF v6, WDTP v6, and WDPL v6. Older semantic-plan
payloads are intentionally unsupported because the planner boundary is replaced atomically.

## Verification

```sh
cargo test -p wasmppt-deck --all-features
cargo clippy -p wasmppt-deck --all-targets --all-features -- -D warnings
cargo test -p wasmppt-deck-template --all-features
cargo clippy -p wasmppt-deck-template --all-targets --all-features -- -D warnings
cargo test -p wasmppt-deck-layout --all-features
cargo clippy -p wasmppt-deck-layout --all-targets --all-features -- -D warnings
cargo test -p wasmppt-deck-compose --all-features
cargo clippy -p wasmppt-deck-compose --all-targets --all-features -- -D warnings
npm run check:core-boundary
```

The contract tests cover stable source identities, deterministic round trips, unknown
diagnostic codes, configured limits, and independent failures for loss, duplication,
reordering, target drift, geometry, continuation metadata, and derived IDs.

## Related documents

- [System architecture](architecture.md) defines how this contract fits package
  generation and rendering.
- [Runtime host adapters](hosts.md) defines the existing native, browser, and workerd
  transport boundaries.
- [Template bindings](bindings.md) describes the separate compiled-template injection
  workload.
- [Cortex Theme Starter compiler](deck-template.md) describes the explicit POTX profile.
- [Semantic layout and pagination](deck-layout.md) defines planner measurement, search, and
  continuation policy.
- [Editable deck composition](deck-compose.md) defines PresentationML, media, overlay, and
  streamed-export behavior.

## Inline equation encoding

WDSF v6 rich text uses bit 4 of the marks byte for math. When set, the byte is followed by
a resource ID, two unsigned 32-bit dimensions in thousandths of an em and an optional MathML
string. Plain runs keep their original encoding. Readers rejecting reserved bits require an
upgrade before consuming decks with this extension.
