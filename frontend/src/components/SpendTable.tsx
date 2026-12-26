import { BACKEND_NAMES, type Backend, type Spend, type SpendRow } from '../api/types'
import { formatCompact, formatInt, formatPct, formatUsd } from '../lib/format'

/** Why a request to a provider has no cost, where it is not a missing rate. */
const NO_COST: Partial<Record<Backend, string>> = {
  higgsfield: 'no estimate was had for them (estimate_cost off, or the estimate failed)',
}

type Tokens = Pick<SpendRow, 'prompt_tokens' | 'cache_read_tokens' | 'cache_write_tokens' | 'gen_tokens'>

/** The token cells of a row: compact, because a long session's exact counts would push the spend out of the panel; those are in the tooltips. */
function TokenCells({ r, tone = '' }: { r: Tokens; tone?: string }) {
  const cell = `py-1 pl-2 text-right tabular-nums ${tone}`
  return (
    <>
      <td className={cell} title={`${formatInt(r.prompt_tokens)} prompt tokens`}>
        {formatCompact(r.prompt_tokens)}
      </td>
      <td className={cell} title={`${formatInt(r.cache_read_tokens)} prompt tokens read from the cache, ${formatInt(r.cache_write_tokens)} written to it`}>
        {r.prompt_tokens > 0 ? formatPct((100 * r.cache_read_tokens) / r.prompt_tokens) : '-'}
      </td>
      <td className={cell} title={`${formatInt(r.gen_tokens)} generated tokens`}>
        {formatCompact(r.gen_tokens)}
      </td>
    </>
  )
}

/** What each cloud provider was asked and charged, at list price, over the session. */
export default function SpendTable({ spend }: { spend: Spend | undefined }) {
  if (!spend) return <p className="text-sm text-zinc-500">No spend data yet.</p>
  if (spend.rows.length === 0) return <p className="text-sm text-zinc-500">No completed cloud requests in this session.</p>
  const sum = (count: (r: SpendRow) => number) => spend.rows.reduce((n, r) => n + count(r), 0)
  const unpriced = sum((r) => r.unpriced)
  const byEstimate = spend.rows.some((r) => r.backend === 'higgsfield')
  const total: Tokens = {
    prompt_tokens: sum((r) => r.prompt_tokens),
    cache_read_tokens: sum((r) => r.cache_read_tokens),
    cache_write_tokens: sum((r) => r.cache_write_tokens),
    gen_tokens: sum((r) => r.gen_tokens),
  }
  return (
    <div>
      <div className="overflow-auto">
        <table className="w-full font-mono text-sm">
          <thead className="text-xs text-zinc-500">
            <tr>
              <th className="pb-1 text-left font-normal">provider</th>
              <th className="pb-1 pl-2 text-right font-normal">requests</th>
              <th className="pb-1 pl-2 text-right font-normal">prompt</th>
              <th className="pb-1 pl-2 text-right font-normal" title="the share of the prompt tokens read from the provider's cache, which it charges at a lower rate">
                cached
              </th>
              <th className="pb-1 pl-2 text-right font-normal">gen</th>
              <th className="pb-1 pl-2 text-right font-normal">spend</th>
            </tr>
          </thead>
          <tbody>
            {spend.rows.map((r) => (
              <tr key={r.backend} className="border-t border-zinc-800/60">
                <td className="py-1 text-zinc-300">{BACKEND_NAMES[r.backend]}</td>
                <td className="py-1 pl-2 text-right tabular-nums">{formatInt(r.requests)}</td>
                <TokenCells r={r} />
                <td className="py-1 pl-2 text-right tabular-nums" title={r.unpriced > 0 ? `${r.unpriced} request(s) without a cost: ${NO_COST[r.backend] ?? 'no rate in the pricing table'}` : undefined}>
                  {formatUsd(r.spend_usd)}
                  {r.unpriced > 0 ? '*' : ''}
                </td>
              </tr>
            ))}
            <tr className="border-t border-zinc-700">
              <td className="py-1 text-zinc-400">total</td>
              <td className="py-1 pl-2 text-right tabular-nums text-zinc-400">{formatInt(sum((r) => r.requests))}</td>
              <TokenCells r={total} tone="text-zinc-400" />
              <td className="py-1 pl-2 text-right tabular-nums text-zinc-50">{formatUsd(spend.total_usd)}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <p className="mt-2 text-xs text-zinc-500">
        List prices from pricing.toml, with cached prompt tokens at the provider's cache rates. The rates for very long prompts and for the priority, fast and flex tiers are not applied.
        {byEstimate ? " Higgsfield bills by the generation and has no tokens: its figure is what its own estimate said each request costs, and a generation that failed, was refused or was canceled counts nothing." : ''}
        {unpriced > 0 ? ` * ${unpriced} completed request(s) have no cost (a model with no rate, or no estimate) and count nothing.` : ''}
      </p>
    </div>
  )
}
