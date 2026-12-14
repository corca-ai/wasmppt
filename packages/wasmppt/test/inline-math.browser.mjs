import assert from 'node:assert/strict'
import { parseZip, inflateEntry } from '../../../scripts/corpus-scorecard.mjs'

/** Compare formula geometry with the real positioned text plan, including long Korean prefixes. */
export async function checkInlineMathBrowserApi(page, measureInlineText = true, templatePath = '/deck-gate-starter.potx') {
  const facts = await page.evaluate(async ({ enabled, templateUrl }) => {
    const { createBrowserEngine, CanvasView, exportHtml } = await import('/dist/browser.js')
    const engine = await createBrowserEngine({ worker: new Worker('/dist/browser-worker.js', { type: 'module' }), measureInlineText: enabled })
    const canvas = document.body.appendChild(document.createElement('canvas'))
    const view = new CanvasView(canvas)
    const results = []
    try {
      const prepared = await engine.prepareDeckTemplate(await (await fetch(templateUrl)).arrayBuffer())
      if (!prepared.ok) throw new Error(JSON.stringify(prepared.diagnostics))
      const template = prepared.value
      const formula = await engine.registerAsset({ mediaType: 'image/svg+xml', bytes: new TextEncoder().encode(
        '<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><text y="12">x</text></svg>'), intrinsicSize: { width: 16, height: 16 } })
      const pngCanvas = document.createElement('canvas')
      pngCanvas.width = 16; pngCanvas.height = 16
      const png = await new Promise(resolve => pngCanvas.toBlob(resolve))
      const fallback = await engine.registerAsset({ mediaType: 'image/png', bytes: new Uint8Array(await png.arrayBuffer()) })
      const deck = engine.createDeck()
      try {
        for (const [prefix, marks] of [
          ['text ', {}], ['text '.repeat(7), {}], ['한글 ', {}], ['한글 '.repeat(7), {}],
          ['Mixed 한글 text 한글 ', { bold: true, italic: true }], ['code '.repeat(5), { inlineCode: true }],
          ['text '.repeat(23), {}], ['한글 '.repeat(23), {}],
        ]) {
          const spec = { key: 'inline', slides: [{ key: 'slide', kind: 'content', nodes: [{
            key: 'paragraph', role: 'prose', split: 'children', content: { kind: 'children', nodes: [
              ...Array.from(prefix.matchAll(/\s*\S+(?:\s+|$)/gu), (match, index) => ({
                key: `prefix-${index}`, role: 'prose', content: { kind: 'text', text: { runs: [{ text: match[0], marks }] } },
              })),
              { key: 'math', role: 'prose', content: { kind: 'svg', assetId: 'formula', fallbackAssetId: 'fallback', sourceText: '$x$' } },
              { key: 'suffix', role: 'prose', split: 'text', content: { kind: 'text', text: { runs: [{ text: ' suffix' }] } } },
            ] },
          }] }] }
          const accepted = await deck.replace({ template, spec, assets: new Map([['formula', formula], ['fallback', fallback]]) })
          if (!accepted.ok) throw new Error(JSON.stringify(accepted.diagnostics))
          const snapshot = accepted.value
          try {
            const { scene } = await view.render(snapshot, { pageId: snapshot.pages[0].id })
            const math = scene.semantics.find(item => item.source && snapshot.sourceIdentity(item.source.semanticId)?.key === 'math')
            const prefixCommand = scene.commands.slice(0, math.firstCommand).findLast(command => command.kind === 'draw-rich-text')
            const { buildRichTextLayout, FontResolver } = await import('/dist/canvas.js')
            const layout = await buildRichTextLayout(canvas.getContext('2d'), prefixCommand, new FontResolver())
            const right = Math.max(...layout.runs.map(run => run.x + run.width)) * 9525
            const sameRow = Math.abs(prefixCommand.bounds.y + prefixCommand.bounds.height / 2
              - math.bounds.y - math.bounds.height / 2) < 1
            const html = await exportHtml(snapshot)
            const copy = new DOMParser().parseFromString(html.html, 'text/html')
            results.push({ prefix, wrapped: !sameRow,
              prefixRows: new Set(scene.commands.slice(0, math.firstCommand)
                .filter(command => command.kind === 'draw-rich-text').map(command => command.bounds.y)).size,
              gap: (math.bounds.x - (sameRow ? right : prefixCommand.bounds.x)) / 9525,
              lineCount: new Set(layout.runs.map(run => run.baseline)).size,
              htmlHasFormula: copy.querySelector('image') !== null,
              exportedBytes: (await new Response(snapshot.exportPptx()).arrayBuffer()).byteLength })
          } finally { await snapshot.dispose() }
        }
      } finally { await deck.dispose(); await formula.dispose(); await fallback.dispose(); await template.dispose() }
    } finally { await view.dispose(); canvas.remove(); engine.dispose() }
    return results
  }, { enabled: measureInlineText, templateUrl: templatePath })
  console.log('Inline formula prefix advances', JSON.stringify(facts))
  for (const fact of facts) {
    assert.ok(Math.abs(fact.gap) < 0.1, JSON.stringify(fact))
    assert.equal(fact.lineCount, 1, 'the renderer must preserve the planner-owned inline row')
    assert.equal(fact.htmlHasFormula, true)
    assert.ok(fact.exportedBytes > 0)
  }
  assert.equal(facts.some(fact => fact.wrapped || fact.prefixRows > 1), true,
    'long prose must wrap at planned atom boundaries')
}

export async function checkRunMath(page) {
  await page.exposeFunction('readGeneratedSlide', bytes => {
    const zip = parseZip(Buffer.from(bytes))
    return Object.fromEntries(['ppt/slides/slide1.xml','ppt/slides/_rels/slide1.xml.rels','[Content_Types].xml',
      ...Array.from(zip.keys()).filter(name => name.startsWith('ppt/slideLayouts/slideLayout'))]
      .map(name => [name, inflateEntry(zip.get(name)).toString()]))
  })
  const result = await page.evaluate(async () => {
    const {createBrowserEngine, CanvasView, exportHtml, exportPortablePptx} = await import('/dist/browser.js')
    const engine = await createBrowserEngine({worker:new Worker('/dist/browser-worker.js',{type:'module'}),measureInlineText:true})
    const view = new CanvasView(document.createElement('canvas'))
    const deck = engine.createDeck()
    try {
      const {value:template} = await engine.prepareDeckTemplate(await (await fetch('/deck-gate-starter.potx')).arrayBuffer())
      const svg = await engine.registerAsset({mediaType:'image/svg+xml',bytes:new TextEncoder().encode(
        '<svg xmlns="http://www.w3.org/2000/svg" width="24" height="16"><rect width="24" height="16" fill="red"/></svg>')})
      const text = {runs:[{text:'Energy '},{text:'x^2',math:{assetId:svg.id,width:1500,height:1000,mathml:'<math><msup><mi>x</mi><mn>2</mn></msup></math>'}}]}
      const accepted = await deck.replace({template,spec:{key:'eq',slides:[{key:'s',kind:'content',nodes:[
        {key:'h',role:'title',content:{kind:'text',text}},
        {key:'t',role:'table',split:'table-rows',content:{kind:'table',table:{headerRows:0,columns:[{key:'col',alignment:'center'}],
          rows:[{key:'row',cells:[{key:'cell',content:text}]}]}}}
      ]}]}})
      if(!accepted.ok) throw Error(JSON.stringify(accepted.diagnostics))
      const snapshot=accepted.value
      const rendered=await view.render(snapshot,{pageId:snapshot.pages[0].id,width:960})
      const offline=await exportHtml(snapshot)
      const doc = new DOMParser().parseFromString(new TextDecoder().decode(offline.bytes),'text/html')
      const figures=doc.querySelectorAll('img[alt="x^2"][src^="data:image/svg+xml"]')
      const count=rendered.scene.commands.filter(c=>c.kind==='draw-rich-text').flatMap(c=>c.frame.paragraphs.flatMap(p=>p.runs)).filter(r=>r.formula).length
      let packed
      const parser = new DOMParser()
      const parseXml = source => parser.parseFromString(source,'application/xml')
      await exportPortablePptx(snapshot, {
        parseXml,
        unpack: async bytes => Object.fromEntries(Object.entries(await window.readGeneratedSlide(Array.from(bytes)))
          .map(([key,source]) => [key,new TextEncoder().encode(source)])),
        pack: parts => { packed = parts; return new Uint8Array() },
      })
      const part = name => parseXml(new TextDecoder().decode(packed[name]))
      const slide = part('ppt/slides/slide1.xml')
      const rels = part('ppt/slides/_rels/slide1.xml.rels')
      const choices = [...slide.getElementsByTagNameNS('*','Choice')].filter(c => c.getAttribute('Requires') === 'a16')
      const images = []
      for (const choice of choices) {
        if (!choice.getElementsByTagNameNS('*','oMath').length) throw Error('missing native equation')
        const blip = choice.nextElementSibling.getElementsByTagNameNS('*','blip')[0]
        const id = blip.getAttribute('r:embed')
        const target = rels.querySelector('[Id="'+id+'"]').getAttribute('Target')
        const bitmap = await createImageBitmap(new Blob([packed[target.replace('../','ppt/')]]))
        images.push(bitmap.width > 0 && bitmap.height > 0)
        bitmap.close()
      }
      await snapshot.dispose(); await template.dispose(); await svg.dispose()
      return [count,figures.length,images]
    } finally {await view.dispose(); await deck.dispose();engine.dispose()}
  })
  assert.deepEqual(result,[2,2,[true,true]])
}
