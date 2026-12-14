import assert from 'node:assert/strict'
import { checkInlineMathBrowserApi, checkRunMath } from './inline-math.browser.mjs'
import { checkProseGutterBrowserApi } from './prose-gutter.browser.mjs'

const spec = (text, presentation = 'seminar') => ({ key: 'browser', layout: { presentation, imageFit: 'contain' }, slides: [
        { key: 'cover', kind: 'content', nodes: [{ key: 'title', role: 'prose', source: { source: 'deck.md', start: 0, end: 10 }, content: { kind: 'text', text: { runs: [{text: text + '\nSecond paragraph'}] } } }] },
        { key: 'detail', kind: 'content', nodes: [{ key: 'body', role: 'prose', content: { kind: 'text', text: { runs: [{ text: 'Detail page' }] } } }] },
      ] })


/** Browser-owned contracts: font registration, paint publication, hit testing and closed HTML. */
export async function checkDeckBrowserApi(page) {
  await checkProseGutterBrowserApi(page)
  await checkRunMath(page)
  await checkInlineMathBrowserApi(page)
  await checkInlineMathBrowserApi(page, true, '/inline-math-monospace.potx')
  const facts = await page.evaluate(async ({ before, after }) => {
    const { createBrowserEngine, CanvasView, exportHtml } = await import('/dist/browser.js')
    const engine = await createBrowserEngine({ worker: new Worker('/dist/browser-worker.js', { type: 'module' }) })
    const view = new CanvasView(document.body.appendChild(document.createElement('canvas')))
    try {
      const prepared = await engine.prepareDeckTemplate(await (await fetch('/deck-gate-starter.potx')).arrayBuffer())
      if (!prepared.ok) throw new Error(JSON.stringify(prepared.diagnostics))
      const template = prepared.value
      const fontBytes = new Uint8Array(await (await fetch('/font.ttf')).arrayBuffer())
      const fonts = await engine.registerFonts(template.describe().requiredFonts.map(family => ({ family, bytes: fontBytes })))
      const deck = engine.createDeck()
      const old = await deck.replace({ template, fonts, spec: before })
      const next = await deck.replace({ template, fonts, spec: after })
      if (!old.ok || !next.ok) throw new Error(JSON.stringify({old, next}))
      const first = old.value
      const second = next.value
      const cancelled = view.render(first, { pageId: first.pages[0].id, width: 800 }).then(() => false, error => error.name === 'AbortError')
      const rendered = await view.render(second, { pageId: second.pages[0].id, width: 800 })
      const originalScene = await first.resolvePage(first.pages[0].id)
      const purposeFonts = [originalScene, rendered.scene].map((scene, index) => scene.commands.filter(command => command.kind === 'draw-rich-text')
        .flatMap(command => command.frame.paragraphs.flatMap(paragraph => paragraph.runs))
        .find(run => run.text.startsWith(index === 0 ? 'Before' : 'After'))?.style.fontSize)
      const rect = view.canvas.getBoundingClientRect()
      const source = rendered.scene.semantics.find(item => item.source !== undefined)
      const hit = view.hitTest({
        x: rect.left + (source.bounds.x + source.bounds.width / 2) / rendered.scene.width * rect.width,
        y: rect.top + (source.bounds.y + source.bounds.height / 2) / rendered.scene.height * rect.height,
      })
      const textGeometry = view.textGeometry()
      const native = textGeometry.find(item => item.nodeKey === 'title')
      const token = native?.ranges.find(item => item.start === 6)
      const textHit = token && view.hitTest({
        x: rect.left + (token.bounds.x + token.bounds.width / 2) / rendered.scene.width * rect.width,
        y: rect.top + (token.bounds.y + token.bounds.height / 2) / rendered.scene.height * rect.height,
      })
      const selected = [first.pages[1].id, first.pages[0].id]
      const html = await exportHtml(first, { pageIds: selected })
      const invalidSelection = await exportHtml(first, { pageIds: ['missing-page'] }).then(() => false, error => error instanceof RangeError)
      const duplicateSelection = await exportHtml(first, { pageIds: [selected[0], selected[0]] }).then(() => false, error => error instanceof RangeError)
      const documentCopy = new DOMParser().parseFromString(html.html, 'text/html')
      const result = {
        firstPurposeFont: purposeFonts[0], secondPurposeFont: purposeFonts[1],
        nativeText: native?.text, nativeRange: textHit?.text, nativeFrozen: Object.isFrozen(textGeometry) && Object.isFrozen(native?.ranges),
        cancelled: await cancelled, hitKey: hit?.nodeKey, hitRevision: hit?.revision,
        width: view.canvas.width, height: view.canvas.height,
        text: rendered.scene.commands.filter(command => command.kind === 'draw-rich-text').flatMap(command => command.frame.paragraphs.flatMap(paragraph => paragraph.runs.map(run => run.text))).join(''),
        selected, htmlPages: html.pageIds, htmlRevision: html.revision, htmlResourceCount: html.resourceCount,
        htmlText: documentCopy.body.textContent, hasEmbeddedFont: /@font-face/.test(html.html) && /data:font\//.test(html.html),
        invalidSelection, duplicateSelection, registeredFontsRemaining: document.fonts.size,
      }
      const codeText = 'def f():\n    return 1'
      const code = await deck.replace({ template, spec: {key:'indentation',slides:[{key:'code-slide',kind:'content',nodes:[{
        key:'code',role:'code',split:'code-lines',source:{source:'code.md',start:0,end:codeText.length},
        content:{kind:'code',code:codeText,language:'python'},
      }]}]} })
      if (!code.ok) throw new Error(JSON.stringify(code.diagnostics))
      await view.render(code.value, {pageId:code.value.pages[0].id,width:800})
      const codeGeometry = view.textGeometry().find(item => item.nodeKey === 'code')
      const definition = codeGeometry?.ranges.find(range => range.start === 0)
      const returned = codeGeometry?.ranges.find(range => range.start === codeText.indexOf('return'))
      result.codeIndentation = !!definition && !!returned && returned.bounds.x > definition.bounds.x
      const codeScene = await code.value.resolvePage(code.value.pages[0].id)
      result.preservedCodeRun = codeScene.commands.some(command => command.kind === 'draw-rich-text' &&
        command.frame.paragraphs.some(paragraph => paragraph.runs.some(run => run.text.startsWith('    ') && run.preserveWhitespace)))
      await code.value.dispose()
      await first.dispose(); await second.dispose(); await fonts.dispose(); await template.dispose(); await deck.dispose()
      result.accountedAfterRelease = await engine.accountedBytes()
      return result
    } finally { await view.dispose(); view.canvas.remove(); engine.dispose() }
  }, { before: spec('Before'), after: spec('After', 'conference') })
  assert.equal(facts.firstPurposeFont, 2400)
  assert.equal(facts.secondPurposeFont, 2800)
  assert.equal(facts.nativeText, 'After\nSecond paragraph')
  assert.deepEqual(facts.nativeRange, { value: 'After\nSecond paragraph', start: 6, end: 12 })
  assert.equal(facts.nativeFrozen, true)
  assert.equal(facts.cancelled, true)
  assert.equal(facts.hitKey, 'title')
  assert.equal(facts.hitRevision, 1)
  assert.equal(facts.width, 800)
  assert.ok(facts.height > 0)
  assert.ok(facts.text.includes('After'))
  assert.deepEqual(facts.htmlPages, facts.selected)
  assert.equal(facts.htmlRevision, 0)
  assert.equal(facts.htmlResourceCount, 1, 'identical registered font bytes embed once and count as a resource')
  assert.ok(facts.htmlText.includes('Before'))
  assert.equal(facts.hasEmbeddedFont, true)
  assert.equal(facts.invalidSelection, true)
  assert.equal(facts.duplicateSelection, true)
  assert.equal(facts.registeredFontsRemaining, 0)
  assert.equal(facts.accountedAfterRelease, 0)
  assert.equal(facts.codeIndentation, true)
  assert.equal(facts.preservedCodeRun, true)
  console.log('Semantic SDK browser contracts passed')
}
