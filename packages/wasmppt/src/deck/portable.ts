import { CanvasView } from './browser.js'
import type { DeckSnapshot } from './engine.js'

type Parts = Record<string, Uint8Array>

/** Host ZIP codec and trusted XML parser for the engine's own generated package only. */
export interface PortablePptxOptions {
  readonly unpack: (bytes: Uint8Array) => Parts | Promise<Parts>
  readonly pack: (parts: Parts) => Uint8Array
  readonly parseXml: (source: string) => Document
  readonly signal?: AbortSignal | undefined
}

const mc = 'http://schemas.openxmlformats.org/markup-compatibility/2006'
const inline = 'urn:wasmppt:inline-math:1'
const office = 'http://schemas.openxmlformats.org/officeDocument/2006/relationships'
const drawing = 'http://schemas.openxmlformats.org/drawingml/2006/main'
const ppt = 'http://schemas.openxmlformats.org/presentationml/2006/main'
const xmlns = 'http://www.w3.org/2000/xmlns/'
const encoder = new TextEncoder()
const decoder = new TextDecoder()

function child(parent: Element, name: string, attrs: Record<string, string> = {}) {
  const ns = name.startsWith('p:')
    ? ppt
    : name.startsWith('a:')
      ? drawing
      : name.startsWith('mc:')
        ? mc
        : parent.namespaceURI
  const item = parent.ownerDocument.createElementNS(ns, name)
  for (const [key, value] of Object.entries(attrs)) item.setAttribute(key, value)
  parent.appendChild(item)
  return item
}

function alternate(shape: Element) {
  const group = shape.ownerDocument.createElementNS(mc, 'mc:AlternateContent')
  // Keynote 15 advertises a14 but drops equations in table cells. Use the
  // later DrawingML capability for the editable representation.
  group.setAttributeNS(xmlns, 'xmlns:a16', 'http://schemas.microsoft.com/office/drawing/2014/main')
  shape.replaceWith(group)
  child(group, 'mc:Choice', { Requires: 'a16' }).appendChild(shape)
  return child(group, 'mc:Fallback')
}

function picture(fallback: Element, shape: Element, id: string) {
  const pic = child(fallback, 'p:pic')
  const nonVisual = child(pic, 'p:nvPicPr')
  const props = shape.getElementsByTagNameNS(ppt, 'cNvPr')[0]!.cloneNode(true) as Element
  props.setAttribute(
    'descr',
    Array.from(shape.getElementsByTagNameNS(drawing, 't'), (t) => t.textContent)
      .join('')
      .slice(0, 4096),
  )
  nonVisual.appendChild(props)
  child(nonVisual, 'p:cNvPicPr')
  child(nonVisual, 'p:nvPr')
  const fill = child(pic, 'p:blipFill')
  child(fill, 'a:blip').setAttributeNS(office, 'r:embed', id)
  child(child(fill, 'a:stretch'), 'a:fillRect')
  const sp = child(pic, 'p:spPr')
  const transform = child(sp, 'a:xfrm')
  for (const part of ['off', 'ext'])
    transform.appendChild(shape.getElementsByTagNameNS(drawing, part)[0]!.cloneNode(true))
  child(child(sp, 'a:prstGeom', { prst: 'rect' }), 'a:avLst')
}

async function crop(canvas: HTMLCanvasElement, x: number, y: number, width: number, height: number) {
  const target = document.createElement('canvas')
  target.width = Math.ceil(width)
  target.height = Math.ceil(height)
  const context = target.getContext('2d')
  if (!context) throw Error('Canvas 2D is unavailable')
  context.drawImage(canvas, x, y, width, height, 0, 0, target.width, target.height)
  const png = await new Promise<Blob | null>((resolve) => target.toBlob(resolve, 'image/png'))
  if (!png) throw Error('Failed to encode equation fallback')
  return new Uint8Array(await png.arrayBuffer())
}

/** Emit the native shape and one mutually exclusive standard picture for non-Office importers. */
export async function exportPortablePptx(
  snapshot: DeckSnapshot,
  options: PortablePptxOptions,
): Promise<Uint8Array> {
  const held = snapshot.retain()
  const canvas = document.createElement('canvas')
  const view = new CanvasView(canvas)
  const op = options.signal ? { signal: options.signal } : {}
  try {
    const source = new Uint8Array(await new Response(held.exportPptx(op)).arrayBuffer())
    const parts = await options.unpack(source)
    let added = 0
    const xml = (name: string) => {
      const bytes = parts[name]
      if (!bytes) throw Error('Missing generated PPTX part: ' + name)
      const doc = options.parseXml(decoder.decode(bytes))
      if (doc.getElementsByTagName('parsererror').length) throw Error('Invalid generated PPTX XML')
      return doc
    }
    const save = (name: string, doc: Document) => {
      parts[name] = encoder.encode(new XMLSerializer().serializeToString(doc))
    }
    for (const page of held.pages) {
      options.signal?.throwIfAborted()
      const file = 'slide' + (page.index + 1) + '.xml'
      const path = 'ppt/slides/' + file
      if (!decoder.decode(parts[path]).includes(inline)) continue
      const slide = xml(path)
      const relPath = 'ppt/slides/_rels/' + file + '.rels'
      const rels = xml(relPath)
      const tree = slide.getElementsByTagNameNS(ppt, 'spTree')[0]!
      const { scene } = await view.render(held, { pageId: page.id, width: 2560, ...op })
      const scale = canvas.width / scene.width
      for (const shape of Array.from(tree.children)) {
        if (!shape.getElementsByTagNameNS(inline, 'formula').length) continue
        options.signal?.throwIfAborted()
        const shapeId = Number(shape.getElementsByTagNameNS(ppt, 'cNvPr')[0]!.getAttribute('id'))
        const region = scene.semantics.find((item) => item.shapeId === shapeId)
        if (!region) throw Error('Missing equation shape in rendered scene')
        const { x, y, width, height } = region.bounds
        if (width <= 0 || height <= 0 || width > scene.width || height > scene.height) continue
        const fallback = alternate(shape)
        // A single picture cannot preserve multiple individual hyperlink hit targets.
        if (shape.getElementsByTagNameNS(drawing, 'hlinkClick').length) {
          const copy = shape.cloneNode(true) as Element
          for (const alt of Array.from(copy.getElementsByTagNameNS(mc, 'AlternateContent'))) {
            alt.replaceWith(...Array.from(alt.getElementsByTagNameNS(mc, 'Fallback')[0]!.children))
          }
          fallback.appendChild(copy)
          continue
        }
        const id = 'mathPreview' + shapeId
        let name = 'math-preview-' + page.index + '-' + shapeId + '.png'
        while ('ppt/media/' + name in parts) name = 'preview-' + name
        const png = await crop(canvas, x * scale, y * scale, width * scale, height * scale)
        added += png.length
        if (added > 64 * 1024 * 1024) throw new RangeError('PPTX equation previews exceed 64 MiB')
        parts['ppt/media/' + name] = png
        child(rels.documentElement, 'Relationship', {
          Id: id,
          Type: office + '/image',
          Target: '../media/' + name,
        })
        picture(fallback, shape, id)
      }
      save(path, slide)
      save(relPath, rels)
    }
    options.signal?.throwIfAborted()
    // The v3 planner uses this empty picture prompt for sizing. Composed
    // shapes have absolute geometry and never inherit this placeholder.
    // Keynote otherwise reports deleted media for the empty prompt.
    for (const path of Object.keys(parts)) {
      if (!/^ppt\/slideLayouts\/slideLayout\d+\.xml$/.test(path)) continue
      const layout = xml(path)
      if (layout.documentElement.getAttribute('matchingName') !== 'wasmppt:content-envelope-v3') continue
      for (const shape of Array.from(layout.getElementsByTagNameNS(ppt, 'sp'))) {
        const prompt = shape.getElementsByTagNameNS(ppt, 'ph')[0]
        if (
          prompt?.getAttribute('type') !== 'pic' ||
          prompt.getAttribute('idx') !== '5' ||
          prompt.getAttribute('hasCustomPrompt') !== '1' ||
          shape.getElementsByTagNameNS(drawing, 'blip').length
        )
          continue
        shape.remove()
        save(path, layout)
      }
    }
    const types = xml('[Content_Types].xml')
    if (added && !Array.from(types.documentElement.children).some((e) => e.getAttribute('Extension') === 'png')) {
      child(types.documentElement, 'Default', { Extension: 'png', ContentType: 'image/png' })
      save('[Content_Types].xml', types)
    }
    return options.pack(parts)
  } finally {
    await view.dispose()
    await held.dispose()
  }
}
