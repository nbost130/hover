import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { runInNewContext } from 'node:vm'
import { heldNotice } from '../public/access.js'

const app = readFileSync(new URL('../public/app.js', import.meta.url), 'utf8')
const source = (name) => app.match(new RegExp(`^function ${name}\\(.*\\{\\n[\\s\\S]*?\\n\\}$`, 'm'))[0]

// The page's own event and view code, with the shortcut notice still held.
function widget() {
  const said = []
  const element = {
    classList: { toggle() {}, remove() {} },
    querySelector: () => element,
    setAttribute() {},
    blur() {},
  }
  const page = {
    surface: 'widget',
    floating: true,
    widgetView: 'compose',
    feedItems: [],
    seenResults: new Set(),
    releaseTalk: undefined,
    waylandSelects: undefined,
    voiceUI: undefined,
    restTimer: 0,
    foldTimer: 0,
    noticeTimer: 0,
    clearTimeout() {},
    $: () => element,
    renderAccess() {},
    renderStatus() {},
    workStatus() {},
    fitDraft() {},
    send: async () => {},
    notify() {},
    sayShortcutNotice: heldNotice('Press Option+Shift+Space', (text) => said.push(text)),
  }
  page.toggleVoice = async () => page.setWidgetView('compact')
  runInNewContext(['event', 'setWidgetView', 'minimizeForTask'].map(source).join('\n'), page)
  return { page, said }
}

test('A console task that reveals the widget leaves the notice for a view with room', () => {
  const { page, said } = widget()
  page.event('desktop', { req_id: 'task' })
  page.event('shown', {})
  assert.deepEqual(said, [])
  page.setWidgetView('compose')
  page.setWidgetView('controls')
  assert.deepEqual(said, ['Press Option+Shift+Space'])
})

test('A console voice toggle is judged after the page has set its view', async () => {
  const { page, said } = widget()
  page.event('voice_toggle', { reqId: 'call' })
  await new Promise(setImmediate)
  assert.deepEqual(said, [])
  page.setWidgetView('compose')
  assert.deepEqual(said, ['Press Option+Shift+Space'])
})
