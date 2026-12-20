#!/usr/bin/env bun
// Hover usage totals from local files only: usage.jsonl plus Decision 2 rows.
//   bun scripts/usage.ts [days] [--json]      (no number means all time)
import { Database } from 'bun:sqlite'
import { existsSync, readFileSync } from 'node:fs'
import { homedir } from 'node:os'
import { join } from 'node:path'

const dir = process.env.HOVER_DATA_DIR || join(homedir(), 'Library/Application Support/ReflexDesk')
const days = Number(process.argv.slice(2).find((a) => /^\d+$/.test(a)) ?? 0)
const since = days ? Date.now() - days * 86_400_000 : 0
// Fish's listed agent rate. The Fish billing page has the real charge.
const fishRate = (at: string) => (at < '2027-01-01' ? 0.035 : 0.07)

type Row = { at: string; service: string; [k: string]: any }
const file = join(dir, 'usage.jsonl')
let unreadable = 0
const rows: Row[] = (existsSync(file) ? readFileSync(file, 'utf8').split('\n') : [])
  .filter(Boolean)
  .flatMap((line) => {
    try {
      return [JSON.parse(line)]
    } catch {
      unreadable++
      return []
    }
  })
const recent = rows.filter((r) => Date.parse(r.at) >= since)
const of = (s: string) => recent.filter((r) => r.service === s)
const sum = (list: Row[], k: string) => list.reduce((n, r) => n + (Number(r[k]) || 0), 0)

let decision = { calls: 0, input: 0, usd: 0 }
const db = join(dir, 'workspace.sqlite')
if (existsSync(db)) {
  // Hover stores these by UTC day, so a window starts at that day's beginning.
  const day = new Date(since).toISOString().slice(0, 10)
  decision = new Database(db, { readonly: true })
    .query('SELECT count(*) calls, coalesce(sum(input),0) input, coalesce(sum(cost),0) usd FROM usage WHERE at>=?')
    .get(day) as typeof decision
}
const voice = [...new Set(of('voice').map((r) => r.provider))].map((provider) => {
  const list = of('voice').filter((r) => r.provider === provider)
  const fish = String(provider).startsWith('fish')
  return {
    provider,
    sessions: list.length,
    minutes: +(sum(list, 'seconds') / 60).toFixed(1),
    estimated_usd: fish ? +list.reduce((n, r) => n + (r.seconds / 60) * fishRate(r.at), 0).toFixed(3) : null,
  }
})
const claude = of('claude')
const crawl = of('firecrawl')
const out = {
  window: days ? `last ${days} days` : 'all time',
  log_starts: rows[0]?.at ?? null,
  decision2: { ...decision, usd: +decision.usd.toFixed(5) },
  voice,
  firecrawl: {
    calls: crawl.length,
    credits: sum(crawl, 'credits'),
    calls_without_credit_count: crawl.filter((r) => r.credits == null).length,
  },
  claude: {
    calls: claude.length,
    input: sum(claude, 'input') + sum(claude, 'cache_write') + sum(claude, 'cache_read'),
    output: sum(claude, 'output'),
    api_equivalent_usd: +sum(claude, 'api_usd').toFixed(4),
  },
  other_model_calls: of('model').length,
  unreadable_lines: unreadable,
}
if (process.argv.includes('--json')) console.log(JSON.stringify(out, null, 2))
else {
  const n = (v: number) => v.toLocaleString('en-US')
  const line = (a: string, b: string) => console.log(a.padEnd(14) + b)
  console.log(`Hover usage, ${out.window}`)
  line('Decision 2', `${n(decision.calls)} calls, $${decision.usd.toFixed(4)}`)
  if (!voice.length) line('Voice', 'no sessions logged')
  for (const v of voice)
    line(
      'Voice',
      `${v.provider}: ${v.sessions} sessions, ${v.minutes} min${v.estimated_usd == null ? '' : `, about $${v.estimated_usd.toFixed(2)}`}`,
    )
  const unknown = out.firecrawl.calls_without_credit_count
  line('Firecrawl', `${crawl.length} calls, ${out.firecrawl.credits} credits${unknown ? ` (${unknown} calls gave no count)` : ''}`)
  line(
    'Claude',
    `${claude.length} calls, ${n(out.claude.input)} tokens in, ${n(out.claude.output)} out (on your plan; $${out.claude.api_equivalent_usd} at API prices)`,
  )
  if (out.other_model_calls) line('Other models', `${out.other_model_calls} calls`)
  if (unreadable) line('Warning', `${unreadable} unreadable lines skipped`)
}
