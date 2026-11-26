import type { RequestRecord } from '../api/types'

/** Header values the gateway stores redacted (`http::redact_headers`), besides `authorization`. */
const REDACTED_HEADERS = ['x-api-key', 'x-goog-api-key', 'hf-api-key', 'hf-secret', 'cookie']

/** A `curl` command that replays the request against the listener it came through, credentials redacted. */
export function copyAsCurl(record: RequestRecord, body: string | null): string {
  const [host, port] = record.listener.split(':')
  const shownHost = host === '0.0.0.0' || host === '[::]' || host === '::' ? '127.0.0.1' : host
  const url = `http://${shownHost}:${port}${record.path}${record.query ? `?${record.query}` : ''}`
  const parts = ['curl', '-sN', record.method !== 'GET' ? `-X ${record.method}` : '', shellQuote(url)].filter(Boolean)
  for (const [name, value] of record.request_headers) {
    if (['host', 'content-length', 'connection', 'accept-encoding', 'x-request-id'].includes(name)) continue
    // Higgsfield's credential is `Authorization: Key <id>:<secret>`, or the legacy `hf-api-key` / `hf-secret` pair.
    const authorization = record.backend === 'higgsfield' ? 'Key <REDACTED>' : 'Bearer <REDACTED>'
    const shown = name === 'authorization' ? authorization : REDACTED_HEADERS.includes(name) ? '<REDACTED>' : value
    parts.push('-H', shellQuote(`${name}: ${shown}`))
  }
  if (body !== null && body !== '' && record.method !== 'GET') {
    parts.push('--data-binary', shellQuote(body))
  }
  return parts.join(' \\\n  ')
}

function shellQuote(s: string): string {
  return `'${s.replace(/'/g, `'\\''`)}'`
}
