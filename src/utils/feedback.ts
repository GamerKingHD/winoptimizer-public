import type { OperationError } from '../api/operation'

export type BannerKind = 'success' | 'error' | 'warning' | 'info'

export interface ActionFeedback {
  type: BannerKind
  title: string
  message: string
}

const RAW_ERROR_PATTERNS = [
  'cannot read properties',
  '__tauri',
  'reading \'invoke\'',
  'reading "invoke"',
  'is not a function',
  'undefined is not an object',
]

const GENERIC_ERROR = 'Something went wrong and nothing was changed by this step. Try again, and if it keeps happening, check Diagnostics Timeline for details.'

export function errorMessage(error: unknown): string {
  if (error && typeof error === 'object') {
    const structured = error as Partial<OperationError>
    if (typeof structured.human_message === 'string' && structured.human_message.trim()) {
      return structured.human_message
    }
    if (structured.code === 'elevation_required' || structured.requires_elevation) {
      return 'This needs administrator approval. Approve the Windows prompt, or run WinOptimizer as administrator.'
    }
    if (structured.code === 'permission_denied') {
      return 'Windows refused access to this item. It was not changed.'
    }
    if (structured.code === 'target_not_found') return 'This item is no longer there, so nothing was changed.'
    if (structured.code === 'target_changed_since_preview') {
      return 'This item changed since you reviewed it, so it was skipped to be safe. Scan or refresh, then review again.'
    }
    if (structured.code === 'operation_cancelled') return 'Cancelled. Nothing further was changed.'
  }
  let raw: string | null = null
  if (typeof error === 'string') raw = error
  else if (error instanceof Error) raw = error.message
  else if (error && typeof error === 'object' && 'message' in error) {
    raw = String((error as { message: unknown }).message)
  }
  if (raw === null) return 'The action failed. No additional details were returned.'
  const lower = raw.toLowerCase()
  if (RAW_ERROR_PATTERNS.some(pattern => lower.includes(pattern))) return GENERIC_ERROR
  return raw
}

export function failure(title: string, error: unknown): ActionFeedback {
  return {
    type: 'error',
    title,
    message: errorMessage(error),
  }
}

export function success(title: string, message: string): ActionFeedback {
  return { type: 'success', title, message }
}

export function isElevationError(error: unknown): boolean {
  if (!error || typeof error !== 'object') return false
  const structured = error as Partial<OperationError>
  return structured.code === 'elevation_required' || structured.requires_elevation === true
}
