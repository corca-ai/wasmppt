# Semantic deck SDK

Use `@corca-ai/wasmppt/deck` for host-neutral authoring types, `/browser` for a browser engine,
Canvas and HTML, and `/node` for an in-process Node engine. Both engines expose the same semantic
API over the checked-in Rust/Wasm implementation. The [Starter POTX contract](deck-template.md)
is required. Arbitrary authored templates use the separate [binding API](browser.md).

For ordinary prose, lists, headers and formula-adjacent text without registered font bytes, browser hosts can enable
`createBrowserEngine({ worker, measureInlineText: true })`. The module Worker measures inline
text with OffscreenCanvas using the Canvas renderer's font resolution and tokenization. The
measurement module loads on the first requested snapshot without exact font bytes; default
generation, exact-font snapshots, and Worker startup do not load it. Concurrent requests share
that module load. Worker protocol cancellation while loading prevents speculative snapshot
creation; SDK aborts retain their existing pre-publication discard behavior. The
accepted snapshot retains those horizontal positions for Canvas, HTML and PPTX; longer Latin or
Korean prefixes therefore do not accumulate estimated-character-width gaps before formulas.
Exact registered font sets retain core shaping. Node, workerd, and browsers without OffscreenCanvas
retain observable fallback metrics. This opt-in uses conservative full planning on edits and
does not promise identical geometry across different installed system fonts.

## Authoring boundary

`DeckSpec` contains a document `key` and ordered `slides`. Slides, nodes, list items, table rows,
columns, and cells have nonempty string keys unique within that document. Keep a key when the
same content moves or changes; allocate a new one for a new semantic object. The SDK owns binary
IDs and WDSF encoding. Hosts must not duplicate either format or derive identity from an offset
that changes on an unrelated edit.

Optional `source` spans describe the current source location, independently of identity. Their
`start` and `end` are UTF-8 byte offsets; `version` is optional host metadata. `DeckSourceText`
converts UTF-16 editor offsets with `toUtf8`, `toUtf16`, and `range`, rejecting positions inside a
Unicode scalar. With no provenance, authoring and rendering still work, but source navigation is
unavailable. The [Rust contracts](deck-engine.md) define roles, rich text, lists, tables, charts,
media relations, and split policy. Product parsing, authorization and UI remain host-owned.

## Document layout

Set `spec.layout` once for the document:

```ts
import type { DeckSpec } from '@corca-ai/wasmppt/deck'

export const seminar: DeckSpec = {
  key: 'research',
  layout: { presentation: 'seminar', imageFit: 'contain' },
  slides: [],
}
```

`presentation` accepts `conference`, `seminar`, or `handout`; omission selects seminar.
`imageFit` accepts only `contain`, including when omitted. Images retain their complete source
aspect without cropping or stretching. Purpose is independent of decorative theme. Templates
opt in to purpose typography and dynamic title space through their explicit generation metadata;
custom regions without that metadata retain their authored styles and frames.

| Purpose | Cover | Content heading | Body | Body floor | Body cap | Caption |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Conference | 40pt | 30pt | 24pt | 22pt | 28pt | 18pt |
| Seminar | 36pt | 28pt | 20pt | 18pt | 24pt | 16pt |
| Handout | 32pt | 26pt | 18pt | 16pt | 22pt | 14pt |

Caption sizes apply only to semantic caption nodes. Ordinary prose, lists and table cells keep
body typography. Ordinary body lanes adapt in half-point preferred steps using measured content
and their final available region after pagination; sparse continuations can recover upward without
adding pages. See the [layout policy](deck-layout.md#presentation-purpose) for eligibility and bounds.
A body with one ordinary prose/list node and one figure image places its first source block on
the left. Generated horizontal media/text lanes include a measured 0.35-inch minimum gutter;
custom regions retain their configured geometry. Source ranges and reading order remain unchanged. Hosts supply purpose and factual semantic roles; the engine owns measured
geometry, candidate selection and page breaks. A host parsing frontmatter reports an invalid
purpose and supplies the seminar fallback. Invalid SDK enum values reject the edit.

Layout options are copied with the complete input tuple before queued work begins. They are
encoded in WDSF v6 and participate in snapshot identity and replanning. Changing purpose replans
every logical slide. Canvas, PPTX, HTML and browser PDF use the same accepted snapshot, and a
retained older snapshot keeps its original layout during subsequent purpose changes.

## Browser example

The host bundler creates a module Worker from `@corca-ai/wasmppt/browser-worker`; see
[Worker asset emission](browser.md#connect-a-worker). This example borrows caller buffers and
returns PPTX and standalone HTML from the same accepted snapshot:

```ts
import { createBrowserEngine, CanvasView, exportHtml } from '@corca-ai/wasmppt/browser'
import type { DeckSpec } from '@corca-ai/wasmppt/deck'

export async function renderAndExport(
  worker: Worker, potx: Uint8Array, canvas: HTMLCanvasElement,
): Promise<{ pptx: ArrayBuffer; html: Uint8Array }> {
  const engine = await createBrowserEngine({ worker })
  const view = new CanvasView(canvas)
  const deck = engine.createDeck()
  try {
    const prepared = await engine.prepareDeckTemplate(potx)
    if (!prepared.ok) throw new Error(prepared.diagnostics.map(item => item.message).join('\n'))
    const template = prepared.value
    try {
      const spec: DeckSpec = {
        key: 'quarterly-report',
        slides: [{ key: 'cover', kind: 'title', nodes: [{
          key: 'heading', role: 'title',
          content: { kind: 'text', text: { runs: [{ text: 'Quarterly report' }] } },
        }] }],
      }
      const accepted = await deck.replace({ template, spec })
      if (!accepted.ok) throw new Error(accepted.diagnostics.map(item => item.message).join('\n'))
      const snapshot = accepted.value
      try {
        const page = snapshot.pages[0]
        if (page) await view.render(snapshot, { pageId: page.id, width: 960 })
        const html = await exportHtml(snapshot, { title: 'Quarterly report' })
        const pptx = await new Response(snapshot.exportPptx()).arrayBuffer()
        return { pptx, html: html.bytes }
      } finally { await snapshot.dispose() }
    } finally { await template.dispose() }
  } finally {
    await view.dispose()
    await deck.dispose()
    engine.dispose()
  }
}
```

For an editor, keep the engine, template, deck, and mounted `CanvasView` objects. Each
`deck.replace({ template, spec, assets, fonts }, { signal })` replaces the complete input tuple
atomically. Calls on one deck are queued in invocation order. Rejected input and cancellation
before publication preserve the accepted revision; a late abort does not roll back a published
success. The first accepted revision is zero. Missing resources and invalid object lifetimes
throw; template/spec/planning rejection returns `{ ok: false, diagnostics }`. Runtime, transport,
and memory-budget failures also throw. Diagnostics have string codes, categories, severity,
optional semantic keys, and source ranges; never branch on a message or numeric code range.

## Inputs and ownership

`prepareDeckTemplate` copies POTX bytes and returns `DeckTemplate`. Its immutable `describe()`
result contains page size, layout capabilities, matching names, region frames and accepted roles,
required font families, and diagnostics. Coordinates are English Metric Units (EMU). No consumer
needs to decode a binary plan or search it for strings.

`registerAsset({ bytes, mediaType, intrinsicSize? })` copies authorized image bytes and returns a
caller-owned `DeckAsset` lease. Equal bytes and metadata share one registration and content `id`.
Pass `assets: new Map([['cover-photo', asset]])` and use `assetId: 'cover-photo'` in the spec, or use
the registration ID directly. SVG content can also name a `fallbackAssetId`; PPTX requires its PNG
fallback. Hosts own fetching and SVG production. Keep a registration between edits to avoid
retransmitting it. Dispose each lease when its owner no longer needs it; accepted snapshots retain
referenced media independently.

`registerFonts([{ family, bytes }])` creates a `DeckFonts` lease. Passing it to `replace` supplies
those exact font bytes to semantic measurement, Canvas and HTML. Font families must be unique;
this API selects face zero and does not expose variable-font axes. Missing faces use deterministic
layout fallback with a `font` diagnostic. Browser faces are scoped by content identity, so two
retained font revisions cannot silently use each other's bytes. HTML checks embedding permission;
PPTX does not embed these registered fonts and its viewer must have suitable fonts installed.

A successful `replace` returns a caller-owned immutable `DeckSnapshot`; the deck separately owns
its current snapshot. `retain()` returns another independently disposable lease. Every owner
must call `dispose()`. Replacing or disposing the deck does not invalidate retained snapshots.
Input buffers are never detached from callers. Engine disposal aborts work, terminates the runtime,
and invalidates all its objects.

## Rendering and export

`CanvasView.render` resolves one page and its resources lazily, paints a detached canvas, then
publishes a complete frame. A newer render cancels the older pending render. `hitTest({ x, y })`
accepts viewport client coordinates and returns semantic key, source, page, revision and bounds.
`textGeometry()` returns immutable source-backed text tokens from the exact native positioned
layout of that displayed frame, with UTF-16 offsets into each returned plain-text stream and
bounds in scene EMU. `hitTest` adds the matching text token when the pointer intersects one.
Rotated, warped or grouped text retains semantic shape navigation. Geometry is bounded to
50,000 tokens and published atomically with the frame; dispose clears it.
The displayed frame keeps small source metadata rather than retaining an entire old package.
The host owns mounting, visibility, scrolling, pixel width and navigation.

`resolvePage(pageId)` exposes the decoded display scene for advanced consumers. Resources remain
lazy references; use `CanvasView` for a complete Canvas rendering operation. Physical page IDs are
stable for a logical key and continuation ordinal. Multi-page logical slides expose a visible
upstream title suffix such as `(1/2)` on every page, derived from the accepted total and measured
before publication. Hosts must not append a second title counter. Source metadata participates in scene
invalidation, so source-only edits cannot return old navigation ranges. Such edits may still
replan; the SDK makes no source-only layout-reuse promise.

`exportHtml(snapshot, { pageIds? })` exports an explicit ordered selection. Omission selects the
non-hidden pages; duplicate or foreign IDs fail. It retains the snapshot until all images,
permitted fonts and print geometry are closed into the artifact. `snapshot.exportPptx()` exports
the complete package, including hidden pages marked hidden, through a pull-driven stream. Read or
cancel that stream: it owns a snapshot lease until completion, cancellation or engine shutdown.
Rendering and either export may read an older retained snapshot while a new revision is accepted.
No application-level revision lock or fabricated session metadata is needed.

## Node example

The `/node` entry is compiled JavaScript, including in an exact-commit Git installation. It needs
no DOM, Worker global, TypeScript loader or private generated-module import:

```ts
import { readFile } from 'node:fs/promises'
import { createNodeEngine } from '@corca-ai/wasmppt/node'

export async function inspectTemplate(path: string) {
  const engine = await createNodeEngine()
  try {
    const prepared = await engine.prepareDeckTemplate(await readFile(path))
    if (!prepared.ok) return prepared
    try { return prepared.value.describe() }
    finally { await prepared.value.dispose() }
  } finally { engine.dispose() }
}
```

Node uses the same in-process dispatch and Rust planner, without browser rendering. Synchronous
Wasm phases run on the calling thread; applications needing CPU isolation must put this adapter
in their own Node worker. Cloudflare's [HTTP adapter](hosts.md#cloudflare-workers) remains separate.

## Limits and verification

`maxRetainedBytes` can tighten the default 256 MiB retained-state account. Registrations, template
bytes and accepted snapshots are charged; each snapshot reserves its complete bounded scene cache
and conservatively charges shared input bytes again. `accountedBytes()` reports this admission
account, not process heap or peak memory. JS metadata, decoded browser images and transient
parser/composer allocations have separate lifetimes and limits. Budget failure publishes no new
snapshot. Release old snapshots to admit further revisions.

The SDK enforces bounded wire payloads, resources, nesting and collection sizes before sending
work to the core. Output pulls are bounded. Browser cancellation is cooperative between bounded
phases; engine disposal is the hard stop. Unknown OOXML preservation and fast-path invalidation
remain governed by [composition](deck-compose.md) and [architecture](architecture.md).

[SDK tests](../packages/wasmppt/test/deck-api.test.mjs) exercise real Wasm snapshots, cancellation,
registered resources, exact fonts, Unicode mapping and retained budgets. The
[browser contract test](../packages/wasmppt/test/deck-api.browser.mjs) runs with the normal browser
host gate and checks concurrent paint publication, hit mapping and selected offline output.

## Partial revisions

A slide-local `plan-atomic-overflow` or `plan-missing-layout` accepts an immutable snapshot containing
ready physical `pages`, source-mapped diagnostics, and `failedSlides` entries
with `logicalSlideKey` and `hidden`. Hosts merge that inventory with their
ordered input to show an error card at the authored slide position. Error cards
are host UI and never synthetic PPTX pages. `pages[index]` remains the native
physical page index, including after a failed logical slide. A deck with only
failed slides has an empty physical page inventory. Subsequent edits can recover
without changing retained older snapshots. Invalid input, invalid templates,
resource failures and work limits still reject the revision globally.

`assertComplete()`, `exportPptx()` and `exportHtml()` reject an incomplete
snapshot, including explicit page selections. A partial preview cannot silently
become a downloadable deck with missing authored content.

## Inline equations

Use `DeckRichTextRun.math` for an equation inside a paragraph or table cell. Supply a registered
SVG `assetId`, positive `width` and `height` in thousandths of an em, and optional Presentation
MathML in `mathml`. Set the run's `text` to readable TeX for fallback. Keep linked or code
content in ordinary text runs. Display equations still use their own block.

### Portable browser export

Use `exportPortablePptx(snapshot, options)` from `/browser` to add standard PNG alternatives
for importers that lose Office Math in tables and text boxes. Supply a trusted XML parser and
bounded ZIP unpack and pack callbacks. This buffered export retains the snapshot, renders only
pages with inline math and limits additional PNG data to 64 MiB. The streaming export remains
available for applications without a browser canvas.

The DrawingML 2014 choice keeps editable shapes and equations. Keynote 15 accepts the earlier
DrawingML 2010 namespace but silently loses table equations, so the portable export selects
the later capability for the native branch. Other importers get one PNG per affected shape,
including the entire table if a cell contains an equation. Shapes containing hyperlinks use
editable TeX fallback text to keep individual targets clickable. The generated v3 layout
omits its unused picture prompt. Source templates remain unchanged.
