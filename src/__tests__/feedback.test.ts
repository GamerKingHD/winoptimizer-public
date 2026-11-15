import { describe, it, expect } from 'vitest'
import { errorMessage, failure, success, isElevationError } from '../utils/feedback'

describe('feedback utils', () => {
  it('errorMessage extracts string directly', () => {
    expect(errorMessage('oops')).toBe('oops')
  })

  it('errorMessage extracts Error.message', () => {
    expect(errorMessage(new Error('fail'))).toBe('fail')
  })

  it('errorMessage extracts object.message', () => {
    expect(errorMessage({ message: 'custom' })).toBe('custom')
  })

  it('errorMessage returns fallback for unknown', () => {
    expect(errorMessage(42)).toBe('The action failed. No additional details were returned.')
  })

  it('never leaks raw IPC/runtime errors to the user (audit F19)', () => {
    const raw = "Cannot read properties of undefined (reading 'invoke')"
    expect(errorMessage(raw)).not.toContain('invoke')
    expect(errorMessage(new Error(raw))).not.toContain('Cannot read properties')
    expect(errorMessage(raw)).toContain('nothing was changed')
  })

  it('prefers human_message and maps known operation codes (audit F19)', () => {
    expect(errorMessage({ code: 'permission_denied', message: 'os error 5', human_message: 'Windows said no.' })).toBe('Windows said no.')
    expect(errorMessage({ code: 'permission_denied', message: 'os error 5' })).toContain('not changed')
    expect(errorMessage({ code: 'target_changed_since_preview', message: 'changed' })).toContain('skipped to be safe')
  })

  it('failure builds ActionFeedback with error type', () => {
    const fb = failure('Title', 'details')
    expect(fb).toEqual({ type: 'error', title: 'Title', message: 'details' })
  })

  it('success builds ActionFeedback with success type', () => {
    const fb = success('Done', 'ok')
    expect(fb).toEqual({ type: 'success', title: 'Done', message: 'ok' })
  })

  it('isElevationError uses structured error fields', () => {
    expect(isElevationError({ code: 'elevation_required', message: 'Administrator approval needed', retryable: true })).toBe(true)
    expect(isElevationError({ code: 'execution_failed', requires_elevation: true })).toBe(true)
    expect(isElevationError('Elevation required')).toBe(false)
    expect(isElevationError({ code: 'execution_failed', message: 'Elevation required' })).toBe(false)
  })
})
