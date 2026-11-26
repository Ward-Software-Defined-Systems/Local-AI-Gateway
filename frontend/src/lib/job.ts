import type { RequestRecord } from '../api/types'

/**
 * A request that submitted a job instead of getting its result: a Higgsfield generation. It has no tokens,
 * and what it shows where other rows show a stop reason is the job's status as last seen.
 */
export function isJobRow(r: RequestRecord): boolean {
  return r.api_format === 'higgsfield_generate'
}

/** The job's status as last seen, with an ellipsis while it can still change. */
export function jobState(r: RequestRecord): string {
  const status = r.stop_reason ?? (r.job_id ? 'submitted' : '-')
  return r.job_pending ? `${status}…` : status
}

/** The job ended without a result: the generation failed or was refused by moderation. */
export function jobFailed(r: RequestRecord): boolean {
  return isJobRow(r) && !r.job_pending && (r.stop_reason === 'failed' || r.stop_reason === 'nsfw')
}

/** The job was canceled before it started. */
export function jobCanceled(r: RequestRecord): boolean {
  return isJobRow(r) && !r.job_pending && r.stop_reason === 'canceled'
}

/**
 * Where a job's cost comes from. The provider's answers carry none: the figure is what its estimate
 * endpoint said this request costs, and a job that failed, was refused or was canceled is not charged.
 */
export function jobCostNote(r: RequestRecord): string {
  if (jobFailed(r) || jobCanceled(r)) return `(not charged: the job ended ${r.stop_reason})`
  return r.job_pending ? "by the provider's estimate; zero if the job does not complete" : "by the provider's estimate for this request"
}
